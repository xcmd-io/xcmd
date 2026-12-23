//! Multi-rename (Ctrl+M): a window with the pattern for new names and a
//! preview of every item's new name, then the progress of the renames.
//!
//! The names come from `xcmd_core::rename`: templates, find and replace,
//! case, the counter, and what is wrong with a new name. Rename stays
//! disabled while anything is; *Untick N problem rows* takes them out.
//! A row's new name can also be typed by hand (double-click, F2), and rows
//! can be dragged (or moved with Alt+↑ / Alt+↓) to change the counter's
//! order.
//!
//! Running, the window shows the progress, the plugin's questions (or its
//! own, when it renames one item at a time) and Stop. The app sends the
//! requests (see `app.rs`): one `renames` request where the plugin has it,
//! one archive rewrite inside an archive, else a `rename` per step, which
//! [`MultiRename::poll`] hands out one after another.

use crate::autoscroll::Area as _;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use eframe::egui::{self, vec2, Align2, FontId, Id, Key, Modifiers, Rect, RichText, Sense, Stroke, Ui};
use xcmd_core::rename::log::{self, LoggedBatch};
use xcmd_core::rename::{self, plan, Case, CaseOf, Field, Options, Preview, Row, State, Step};
use xcmd_protocol::{Choice, ColumnDef, DetailItem, Entry, NameRules, PluginInfo, Value};

use crate::dialog::{self, Button};
use crate::find_dlg;
use crate::theme::Theme;

/// An item to rename, with its lazy values if known.
pub type Item = (Entry, Option<Vec<(String, Value)>>);

/// The window's size when it opens, and the least.
pub const SIZE: egui::Vec2 = egui::Vec2::new(820.0, 620.0);
pub const MIN_SIZE: egui::Vec2 = egui::Vec2::new(600.0, 440.0);
/// Lazy column values asked for in one `details` request.
pub const DETAILS_BATCH: usize = 64;
const ROW_H: f32 = 22.0;
/// The preview follows typing this much later (it may be many rows).
const DEBOUNCE: Duration = Duration::from_millis(60);

/// What the window asks the app to do.
pub enum Action {
    /// Cancel, Close, Escape or the window's close button (not running).
    Close,
    /// Rename.
    Start,
    /// Stop the renames.
    Stop,
    /// The answer to the question shown: the plugin's (`q`) or ours.
    Answer { q: Option<u64>, choice: String, all: bool },
    /// Save the fields as preset `name` (replacing one of that name).
    SavePreset(String),
    DeletePreset(String),
}

pub struct Question {
    /// The plugin's question number; None: the window's own (a step of
    /// one rename at a time failed).
    pub q: Option<u64>,
    pub message: String,
    pub choices: Vec<Choice>,
    pub all_allowed: bool,
    pub for_all: bool,
}

pub enum Stage {
    /// Filling in the pattern.
    Edit,
    Running,
    Asking(Question),
    /// Stop was pressed: waiting for the plugin.
    Stopping,
    /// Ended, with something to say (else the window closes).
    Done(Summary),
}

#[derive(Default)]
pub struct Summary {
    pub renamed: usize,
    pub not_renamed: usize,
    /// Items left under a temporary name, both their names being taken.
    pub stuck: Vec<String>,
    pub error: Option<String>,
    pub stopped: bool,
}

impl Summary {
    /// All renamed, nothing to tell.
    pub fn clean(&self) -> bool {
        self.not_renamed == 0 && self.stuck.is_empty() && self.error.is_none() && !self.stopped
    }
}

/// How the renames reach the plugin.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// A `rename` request for each step, one after another.
    Steps,
    /// One request for all (`renames`, or an archive rewrite).
    Batch,
}

/// The renames running.
pub struct Run {
    pub steps: Vec<Step>,
    pub done: Vec<bool>,
    skipped: Vec<bool>,
    pub mode: Mode,
    /// The request running, and (Steps) for which step.
    pub req: Option<u64>,
    pub req_step: Option<usize>,
    next: usize,
    log: Option<log::Writer>,
    /// The folder's names before, for putting temporary names right.
    before: Vec<String>,
    /// Temporary names left were dealt with (steps added for them).
    recovered: bool,
    stuck: Vec<String>,
    /// The answer "for the rest" to our own questions.
    always: Option<String>,
    stop: bool,
    error: Option<String>,
    /// How many items it is about (rows renamed).
    rows: usize,
}

impl Run {
    fn skip(&mut self, i: usize, rules: &NameRules) {
        self.skipped[i] = true;
        for j in plan::dependents(&self.steps, i, rules) {
            self.skipped[j] = true;
        }
    }

    fn mark_done(&mut self, i: usize) {
        if !self.done[i] {
            self.done[i] = true;
            if let Some(log) = &mut self.log {
                let _ = log.done(i);
            }
        }
    }

    /// Steps done that put an item at its new name (not at a temporary one).
    fn renamed(&self) -> usize {
        self.steps.iter().zip(&self.done).filter(|(s, &d)| d && !plan::is_temp(&s.to)).count()
    }

    pub fn done_count(&self) -> usize {
        self.done.iter().filter(|&&d| d).count()
    }
}

/// What [`MultiRename::poll`] says to do next.
pub enum Poll {
    /// Send `rename` for step `i`.
    Send(usize, Step),
    /// Nothing for now.
    Idle,
    /// It ended (the summary is in the stage).
    Finished,
}

/// The Multi-rename window of one folder.
pub struct MultiRename {
    pub id: u64,
    pub plugin: usize,
    /// The plugin's key, for the log; None: not logged (inside an archive).
    pub log_key: Option<String>,
    pub dir: String,
    /// What the folder is drawn as.
    pub dir_icon: crate::drives::PlaceIcon,
    pub sep: String,
    folder_name: String,
    pub rules: NameRules,
    columns: Vec<ColumnDef>,
    slots: Vec<Option<usize>>,
    pub rows: Vec<Row>,
    entries: Vec<Option<Entry>>,
    details: HashMap<String, Vec<(String, Value)>>,
    /// Names whose lazy values were asked for.
    asked: HashSet<String>,
    /// The folder's items that are not rows.
    others: Vec<String>,
    pub opts: Options,
    preview: Preview,
    dirty: bool,
    changed: Instant,
    /// Undoing this batch of the log.
    pub undo_of: Option<u64>,
    /// Undo: the folder is being read (to see what is still there).
    pub loading: bool,
    /// Undo: items of the batch no longer there.
    gone: usize,
    pub stage: Stage,
    pub run: Option<Run>,
    /// The list's current row.
    cursor: usize,
    /// A row whose new name is being typed, and the text.
    editing: Option<(usize, String)>,
    edit_focus: bool,
    /// A row being dragged, to before which row it would go.
    drag: Option<(usize, usize)>,
    scroll_to_cursor: bool,
    /// The list has the keyboard.
    list_focus: bool,
    preset_name: String,
    /// The Counter fields as typed (start, step, digits).
    counter_text: [String; 3],
    focus_name: bool,
    /// One of the window's fields had the keyboard last frame.
    pub has_focus: bool,
}

/// What a new window starts from: the folder, its plugin, the items.
pub struct Setup<'a> {
    pub id: u64,
    pub plugin: usize,
    pub log_key: Option<String>,
    pub dir: String,
    pub info: &'a PluginInfo,
    /// The items, in order, with their lazy values if known.
    pub items: Vec<Item>,
    pub others: Vec<String>,
    pub opts: Options,
}

impl MultiRename {
    pub fn new(s: Setup<'_>) -> Self {
        let folder_name = xcmd_core::path::file_name(&s.dir, &s.info.sep);
        let mut details = HashMap::new();
        let mut rows = Vec::with_capacity(s.items.len());
        let mut entries = Vec::with_capacity(s.items.len());
        for (e, d) in s.items {
            if let Some(d) = d {
                details.insert(e.name.clone(), d);
            }
            rows.push(Row::new(e.name.clone(), e.is_dir()));
            entries.push(Some(e));
        }
        MultiRename {
            id: s.id,
            plugin: s.plugin,
            log_key: s.log_key,
            folder_name,
            sep: s.info.sep.clone(),
            dir: s.dir,
            dir_icon: crate::drives::PlaceIcon::Folder,
            rules: s.info.names.clone(),
            columns: s.info.columns.clone(),
            slots: s.info.value_slots(),
            rows,
            entries,
            details,
            asked: HashSet::new(),
            others: s.others,
            opts: s.opts.clone(),
            preview: Preview::default(),
            dirty: true,
            changed: Instant::now() - DEBOUNCE,
            undo_of: None,
            loading: false,
            gone: 0,
            stage: Stage::Edit,
            run: None,
            cursor: 0,
            editing: None,
            edit_focus: false,
            drag: None,
            scroll_to_cursor: false,
            list_focus: false,
            preset_name: String::new(),
            counter_text: counter_texts(&s.opts),
            focus_name: true,
            has_focus: false,
        }
    }

    /// A window undoing `batch`: its items under their names now, each with
    /// its name before as its new name. The folder is read first (see
    /// [`listed`](Self::listed)).
    pub fn undo(id: u64, plugin: usize, info: &PluginInfo, batch: &LoggedBatch) -> Self {
        let mut w = MultiRename::new(Setup {
            id,
            plugin,
            log_key: Some(batch.plugin.clone()),
            dir: batch.path.clone(),
            info,
            items: Vec::new(),
            others: Vec::new(),
            opts: Options::default(),
        });
        for (now, before) in batch.undo_rows() {
            w.rows.push(Row { manual: Some(before), ..Row::new(now, false) });
            w.entries.push(None);
        }
        w.undo_of = Some(batch.id);
        w.loading = true;
        w.focus_name = false;
        w
    }

    /// Undo: the folder's items, as read now. Rows no longer there go;
    /// the rest of the folder holds names the rows can't take.
    pub fn listed(&mut self, items: Vec<Entry>) {
        self.loading = false;
        let by_name: HashMap<&str, &Entry> = items.iter().map(|e| (e.name.as_str(), e)).collect();
        let before = self.rows.len();
        let (mut rows, mut entries) = (Vec::new(), Vec::new());
        for r in self.rows.drain(..) {
            if let Some(e) = by_name.get(r.name.as_str()) {
                rows.push(Row { is_dir: e.is_dir(), ..r });
                entries.push(Some((*e).clone()));
            }
        }
        self.gone = before - rows.len();
        let names: HashSet<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        self.others = items.iter().filter(|e| !names.contains(e.name.as_str())).map(|e| e.name.clone()).collect();
        (self.rows, self.entries) = (rows, entries);
        self.dirty = true;
    }

    /// Undo: the folder couldn't be read.
    pub fn list_failed(&mut self, message: String) {
        self.loading = false;
        self.stage = Stage::Done(Summary { error: Some(format!("Can't read {}: {message}", self.dir)), ..Summary::default() });
    }

    pub fn title(&self) -> String {
        let place = if self.folder_name.is_empty() { self.dir.as_str() } else { self.folder_name.as_str() };
        if self.undo_of.is_some() {
            format!("Undo multi-rename in {place}")
        } else {
            format!("Multi-rename in {place}")
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self.stage, Stage::Running | Stage::Asking(_) | Stage::Stopping)
    }

    pub fn focus(&mut self) {
        if matches!(self.stage, Stage::Edit) && self.undo_of.is_none() {
            self.focus_name = true;
        }
    }

    // --------------------------------------------------------- preview --

    fn value(&self, i: usize, def: &ColumnDef) -> Option<Value> {
        if def.lazy {
            let d = self.details.get(&self.rows[i].name)?;
            return Some(d.iter().find(|(k, _)| *k == def.key).map_or(Value::Null, |(_, v)| v.clone()));
        }
        let slot = self.columns.iter().position(|c| c.key == def.key).and_then(|c| self.slots[c]);
        Some(match (&self.entries[i], slot) {
            (Some(e), Some(s)) => e.value(s).clone(),
            _ => Value::Null,
        })
    }

    /// Computes the preview again if something changed (and typing paused).
    fn refresh(&mut self, ctx: &egui::Context) {
        if !self.dirty || self.loading {
            return;
        }
        let wait = DEBOUNCE.saturating_sub(self.changed.elapsed());
        if !wait.is_zero() {
            ctx.request_repaint_after(wait);
            return;
        }
        self.dirty = false;
        let folder = rename::Folder {
            name: &self.folder_name,
            sep: &self.sep,
            rules: &self.rules,
            columns: &self.columns,
            others: &self.others,
        };
        let value = |i: usize, def: &ColumnDef| self.value(i, def);
        self.preview = rename::preview(&self.rows, &self.opts, &folder, &value);
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
    }

    fn changed(&mut self) {
        self.dirty = true;
        self.changed = Instant::now();
    }

    /// Names whose lazy values the preview waits for, not asked for yet,
    /// and the columns: for a `details` request. At most
    /// [`DETAILS_BATCH`] names at a time.
    pub fn wanted_details(&mut self) -> Option<(Vec<String>, Vec<String>)> {
        if self.preview.counts.waiting == 0 || !matches!(self.stage, Stage::Edit) {
            return None;
        }
        let used: HashSet<String> = [&self.opts.name, &self.opts.ext]
            .iter()
            .filter_map(|t| rename::Template::parse(t).ok())
            .flat_map(|t| t.columns().map(|(k, _)| k.to_owned()).collect::<Vec<_>>())
            .collect();
        let keys: Vec<String> = self.columns.iter().filter(|c| c.lazy && used.contains(&c.key)).map(|c| c.key.clone()).collect();
        if keys.is_empty() {
            return None;
        }
        let names: Vec<String> = self
            .rows
            .iter()
            .zip(&self.preview.rows)
            .filter(|(r, o)| o.state == State::Waiting && !self.asked.contains(&r.name))
            .map(|(r, _)| r.name.clone())
            .take(DETAILS_BATCH)
            .collect();
        if names.is_empty() {
            return None;
        }
        self.asked.extend(names.iter().cloned());
        Some((names, keys))
    }

    /// Lazy values arrived.
    pub fn got_details(&mut self, items: Vec<DetailItem>) {
        for it in items {
            let d = self.details.entry(it.name).or_default();
            for (k, v) in it.values {
                match d.iter_mut().find(|(dk, _)| *dk == k) {
                    Some(slot) => slot.1 = v,
                    None => d.push((k, v)),
                }
            }
        }
        self.dirty = true;
    }

    /// A `details` request failed: those values stay empty.
    pub fn details_failed(&mut self, names: &[String], keys: &[String]) {
        for n in names {
            let d = self.details.entry(n.clone()).or_default();
            for k in keys {
                if !d.iter().any(|(dk, _)| dk == k) {
                    d.push((k.clone(), Value::Null));
                }
            }
        }
        self.dirty = true;
    }

    /// The renames in order (see `xcmd_core::rename::plan`).
    pub fn plan(&self) -> Result<Vec<Step>, String> {
        let renames = self.preview.renames(&self.rows);
        let mut others = self.others.clone();
        others.extend(self.rows.iter().zip(&self.preview.rows).filter(|(_, o)| o.state != State::Renamed).map(|(r, _)| r.name.clone()));
        plan::plan(&renames, &others, &self.rules)
    }

    // ------------------------------------------------------------- run --

    /// Starts running `steps` (written to `log`, if any).
    pub fn start(&mut self, steps: Vec<Step>, mode: Mode, log: Option<log::Writer>) {
        let mut before = self.others.clone();
        before.extend(self.rows.iter().map(|r| r.name.clone()));
        let n = steps.len();
        self.run = Some(Run {
            done: vec![false; n],
            skipped: vec![false; n],
            steps,
            mode,
            req: None,
            req_step: None,
            next: 0,
            log,
            before,
            recovered: false,
            stuck: Vec::new(),
            always: None,
            stop: false,
            error: None,
            rows: self.preview.counts.renamed,
        });
        self.editing = None;
        self.stage = Stage::Running;
    }

    /// The request for the renames (or a step) was sent.
    pub fn sent(&mut self, req: u64, step: Option<usize>) {
        if let Some(run) = &mut self.run {
            run.req = Some(req);
            run.req_step = step;
        }
    }

    /// What to do next.
    pub fn poll(&mut self) -> Poll {
        let rules = self.rules.clone();
        let Some(run) = &mut self.run else { return Poll::Idle };
        if run.req.is_some() || matches!(self.stage, Stage::Asking(_) | Stage::Done(_)) {
            return Poll::Idle;
        }
        if run.mode == Mode::Batch {
            // Its request ended: what wasn't done won't be.
            for i in 0..run.steps.len() {
                if !run.done[i] {
                    run.skipped[i] = true;
                }
            }
            run.mode = Mode::Steps;
            run.next = run.steps.len();
        }
        if run.stop && !run.recovered {
            for i in run.next..run.steps.len() {
                if !run.done[i] {
                    run.skipped[i] = true;
                }
            }
        }
        if run.stop && run.recovered && run.next < run.steps.len() {
            // Stopped again while putting temporary names right: leave them.
            for i in run.next..run.steps.len() {
                if !run.done[i] && plan::is_temp(&run.steps[i].from) {
                    run.stuck.push(run.steps[i].from.clone());
                }
            }
            run.next = run.steps.len();
        }
        loop {
            while run.next < run.steps.len() && (run.done[run.next] || run.skipped[run.next]) {
                run.next += 1;
            }
            if run.next < run.steps.len() {
                return Poll::Send(run.next, run.steps[run.next].clone());
            }
            if run.recovered {
                break;
            }
            // Items left under a temporary name: on to their new name, or
            // back to their old one.
            run.recovered = true;
            let (fix, stuck) = plan::recovery(&run.steps, &run.done, &run.before, &rules);
            run.stuck.extend(stuck);
            for s in fix {
                if let Some(log) = &mut run.log {
                    let _ = log.add(&s);
                }
                run.steps.push(s);
                run.done.push(false);
                run.skipped.push(false);
            }
        }
        // Ended.
        let renamed = run.renamed();
        let summary = Summary {
            renamed,
            not_renamed: run.rows.saturating_sub(renamed),
            stuck: std::mem::take(&mut run.stuck),
            error: run.error.take(),
            stopped: run.stop,
        };
        if let Some(log) = run.log.take() {
            let how = if summary.error.is_some() {
                log::end::ERROR
            } else if summary.stopped {
                log::end::STOPPED
            } else {
                log::end::DONE
            };
            let _ = log.end(how);
        }
        self.stage = Stage::Done(summary);
        Poll::Finished
    }

    /// Steps mode: step `i` was done.
    pub fn step_done(&mut self, i: usize) {
        if let Some(run) = &mut self.run {
            run.req = None;
            run.req_step = None;
            run.mark_done(i);
            if matches!(self.stage, Stage::Running) && run.stop {
                self.stage = Stage::Stopping;
            }
        }
    }

    /// Steps mode: step `i` failed with `message`.
    pub fn step_failed(&mut self, i: usize, message: &str) {
        let rules = self.rules.clone();
        let Some(run) = &mut self.run else { return };
        run.req = None;
        run.req_step = None;
        if run.stop || run.recovered {
            if run.recovered && plan::is_temp(&run.steps[i].from) {
                run.stuck.push(run.steps[i].from.clone());
            }
            run.skip(i, &rules);
            return;
        }
        match run.always.as_deref() {
            Some("skip") => run.skip(i, &rules),
            Some(_) => {} // try again
            None => {
                let s = &run.steps[i];
                let shown = |n: &str| if plan::is_temp(n) { "a temporary name".to_owned() } else { format!("“{n}”") };
                self.stage = Stage::Asking(Question {
                    q: None,
                    message: format!("Could not rename {} to {}: {message}", shown(&s.from), shown(&s.to)),
                    choices: vec![Choice::new("retry", "Try again"), Choice::new("skip", "Skip")],
                    all_allowed: true,
                    for_all: false,
                });
            }
        }
    }

    /// Batch mode: the plugin renamed `name` to `to`; the step's number.
    pub fn item_done(&mut self, name: &str, to: &str) -> Option<usize> {
        let run = self.run.as_mut()?;
        let i = (0..run.steps.len()).find(|&i| !run.done[i] && run.steps[i].from == name && run.steps[i].to == to)?;
        run.mark_done(i);
        Some(i)
    }

    /// Batch mode: the request ended (`error`: why, unless just stopped).
    pub fn batch_ended(&mut self, error: Option<String>) {
        if let Some(run) = &mut self.run {
            run.req = None;
            if error.is_some() {
                run.error = error;
            }
            if matches!(self.stage, Stage::Asking(_)) {
                self.stage = Stage::Running;
            }
        }
    }

    /// The plugin asks something (batch mode).
    pub fn ask(&mut self, q: Question) {
        self.stage = Stage::Asking(q);
    }

    /// Our own question was answered (Steps mode).
    pub fn answered(&mut self, choice: &str, all: bool) {
        let rules = self.rules.clone();
        let Some(run) = &mut self.run else { return };
        if all {
            run.always = Some(choice.to_owned());
        }
        if choice == "skip" {
            if let Some(i) = (run.next < run.steps.len()).then_some(run.next) {
                run.skip(i, &rules);
            }
        }
        self.stage = if run.stop { Stage::Stopping } else { Stage::Running };
    }

    /// Stop: no more steps (temporary names are still put right).
    pub fn stop(&mut self) {
        let rules = self.rules.clone();
        if let Some(run) = &mut self.run {
            run.stop = true;
            // A question of ours open: its step is skipped.
            if matches!(self.stage, Stage::Asking(Question { q: None, .. })) && run.next < run.steps.len() {
                run.skip(run.next, &rules);
            }
        }
        if self.is_running() {
            self.stage = Stage::Stopping;
        }
    }

    // -------------------------------------------------------------- UI --

    /// Draws the window's contents. `presets`: the names of the saved
    /// presets, to pick one (`load` gets its fields).
    pub fn ui(&mut self, ui: &mut Ui, theme: &Theme, own_window: bool, presets: &[String], load: &dyn Fn(&str) -> Option<Options>) -> Option<Action> {
        let ctx = ui.ctx().clone();
        self.refresh(&ctx);
        let mut action = None;
        let esc = (own_window || self.has_focus) && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        if esc {
            if self.editing.take().is_some() {
                // Only the row's editing ends.
            } else if self.is_running() {
                return Some(Action::Stop);
            } else {
                return Some(Action::Close);
            }
        }
        let footer_h = dialog::BUTTON.y + 2.0 * dialog::FOOTER_PAD + 1.0;
        let full = ui.max_rect();
        let body = Rect::from_min_max(full.min, egui::pos2(full.max.x, full.max.y - footer_h));
        let mut body_ui = ui.new_child(egui::UiBuilder::new().max_rect(body.shrink2(vec2(dialog::PAD, 14.0))));
        let ui_b = &mut body_ui;
        if matches!(self.stage, Stage::Edit) {
            {
                if self.loading {
                    ui_b.label(RichText::new("Reading the folder…").color(theme.muted));
                } else {
                    if self.undo_of.is_some() {
                        self.undo_header(ui_b, theme);
                    } else {
                        action = self.fields(ui_b, theme, presets, load);
                    }
                    ui_b.add_space(8.0);
                    self.list(ui_b, theme);
                }
            }
        } else {
            self.progress(ui_b, theme, &mut action);
        }
        // Footer.
        let mut footer_ui = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_max(egui::pos2(full.min.x + dialog::PAD, body.max.y), egui::pos2(full.max.x - dialog::PAD, full.max.y))));
        let enter = ctx.input(|i| i.key_pressed(Key::Enter) && i.modifiers.is_none()) && self.editing.is_none() && !self.preset_field_focused(&ctx);
        match &self.stage {
            Stage::Edit => {
                let ready = self.preview.ready() && !self.loading;
                let verb = if self.undo_of.is_some() { "Undo" } else { "Rename" };
                let r = dialog::footer(&mut footer_ui, theme, own_window, &[Button::primary(verb).enabled(ready), Button::plain("Cancel")]);
                if r[0].clicked() || (enter && ready && (own_window || self.has_focus)) {
                    action = Some(Action::Start);
                }
                if r[1].clicked() {
                    action = Some(Action::Close);
                }
            }
            Stage::Running | Stage::Asking(_) => {
                if dialog::footer(&mut footer_ui, theme, own_window, &[Button::plain("Stop")])[0].clicked() {
                    action = Some(Action::Stop);
                }
            }
            Stage::Stopping => {
                dialog::footer(&mut footer_ui, theme, own_window, &[Button::plain("Stopping…").enabled(false)]);
            }
            Stage::Done(_) => {
                let r = dialog::footer(&mut footer_ui, theme, own_window, &[Button::primary("Close")]);
                if r[0].clicked() || (enter && own_window) {
                    action = Some(Action::Close);
                }
            }
        }
        self.has_focus = ctx.memory(|m| m.focused()).is_some_and(|f| self.owns(f)) || self.list_focus;
        action
    }

    /// Another set of fields (a preset): the counter's texts follow.
    fn set_opts(&mut self, o: Options) {
        self.counter_text = counter_texts(&o);
        self.opts = o;
    }

    /// Counter field `i` (start, step, digits): a whole number, red while
    /// it isn't one (the counter keeps its last good value).
    fn counter_field(&mut self, ui: &mut Ui, theme: &Theme, i: usize, what: &str, width: f32) {
        let id = self.id(what);
        let text = &mut self.counter_text[i];
        let value = text.trim().parse::<i64>().ok().filter(|v| i != 2 || (1..=20).contains(v));
        field(ui, theme, id, text, width, "", value.is_none());
        let Some(v) = text.trim().parse::<i64>().ok().filter(|v| i != 2 || (1..=20).contains(v)) else { return };
        let c = &mut self.opts.counter;
        match i {
            0 => c.start = v,
            1 => c.step = v,
            _ => c.digits = v as usize,
        }
    }

    fn id(&self, what: &str) -> Id {
        Id::unique(("xcmd-multi-rename", self.id, what))
    }

    fn owns(&self, id: Id) -> bool {
        ["name", "ext", "find", "replace", "preset", "edit", "start", "step", "digits"].iter().any(|w| self.id(w) == id)
    }

    fn preset_field_focused(&self, ctx: &egui::Context) -> bool {
        ctx.memory(|m| m.has_focus(self.id("preset")))
    }

    fn undo_header(&self, ui: &mut Ui, theme: &Theme) {
        dialog::heading(ui, theme, "Rename these items back to their names before");
        dialog::context_box(ui, theme, &self.dir, self.dir_icon);
        if self.gone > 0 {
            let n = self.gone;
            ui.add_space(4.0);
            let text = if n == 1 { "1 item is no longer there".to_owned() } else { format!("{n} items are no longer there") };
            ui.label(RichText::new(text).size(12.5).color(theme.muted));
        }
    }

    /// The pattern's fields. Returns preset actions.
    fn fields(&mut self, ui: &mut Ui, theme: &Theme, presets: &[String], load: &dyn Fn(&str) -> Option<Options>) -> Option<Action> {
        let mut action = None;
        let before = self.opts.clone();
        let label_w = 92.0;
        let gap = 12.0;
        // Two label + field pairs, the gap between them, and the spacing
        // egui puts between the five items of a row.
        let spacing = ui.spacing().item_spacing.x;
        let half = ((ui.available_width() - 2.0 * label_w - gap - 4.0 * spacing - 2.0) / 2.0).floor().max(120.0);
        let error = self.preview.error.clone();
        let err_on = |f: Field| error.as_ref().is_some_and(|e| e.field == f);
        // Name and extension.
        ui.horizontal(|ui| {
            label(ui, theme, "New name", label_w);
            let r = field(ui, theme, self.id("name"), &mut self.opts.name, half, "[N]", err_on(Field::Name));
            if std::mem::take(&mut self.focus_name) {
                r.request_focus();
            }
            ui.add_space(gap);
            label(ui, theme, "Extension", label_w);
            field(ui, theme, self.id("ext"), &mut self.opts.ext, half, "[E]", err_on(Field::Ext));
        });
        ui.add_space(4.0);
        // Find and replace.
        ui.horizontal(|ui| {
            label(ui, theme, "Find", label_w);
            field(ui, theme, self.id("find"), &mut self.opts.find, half, "", err_on(Field::Find));
            ui.add_space(gap);
            label(ui, theme, "Replace with", label_w);
            field(ui, theme, self.id("replace"), &mut self.opts.replace, half, "", false);
        });
        ui.horizontal(|ui| {
            ui.add_space(label_w + 6.0);
            ui.spacing_mut().item_spacing.x = 18.0;
            find_dlg::checkbox(ui, theme, self.id("regex"), &mut self.opts.regex, "Regular expression", None, true, Some("Find is a regular expression; $1 in Replace is its first group"));
            find_dlg::checkbox(ui, theme, self.id("match-case"), &mut self.opts.match_case, "Match case", None, true, None);
            find_dlg::checkbox(ui, theme, self.id("ext-too"), &mut self.opts.ext_too, "In the extension too", None, true, Some("Find and replace in the whole name, not just before the extension"));
        });
        ui.add_space(4.0);
        // Case and counter.
        ui.horizontal(|ui| {
            label(ui, theme, "Case", label_w);
            let cases: Vec<(Case, &str)> = Case::ALL.iter().map(|c| (*c, c.label())).collect();
            find_dlg::dropdown(ui, theme, self.id("case"), &mut self.opts.case, &cases, 140.0);
            ui.add_enabled_ui(self.opts.case != Case::Unchanged, |ui| {
                let of: Vec<(CaseOf, &str)> = CaseOf::ALL.iter().map(|c| (*c, c.label())).collect();
                find_dlg::dropdown(ui, theme, self.id("case-of"), &mut self.opts.case_of, &of, 150.0);
            });
            ui.add_space(gap);
            words(ui, theme, "Counter [C] from");
            self.counter_field(ui, theme, 0, "start", 64.0);
            words(ui, theme, "step");
            self.counter_field(ui, theme, 1, "step", 52.0);
            words(ui, theme, "digits");
            self.counter_field(ui, theme, 2, "digits", 44.0);
        });
        ui.add_space(4.0);
        // Presets.
        ui.horizontal(|ui| {
            label(ui, theme, "Presets", label_w);
            // 0: the prompt, 1: the default fields, 2…: the saved presets.
            let mut options: Vec<(usize, &str)> = vec![(0, if presets.is_empty() { "None saved" } else { "Use a preset…" }), (1, "Default: [N] and [E]")];
            options.extend(presets.iter().enumerate().map(|(i, p)| (i + 2, p.as_str())));
            let mut pick = 0usize;
            find_dlg::dropdown(ui, theme, self.id("presets"), &mut pick, &options, 170.0);
            match pick {
                1 => self.set_opts(Options::default()),
                n if n >= 2 => {
                    if let Some(o) = load(&presets[n - 2]) {
                        self.set_opts(o);
                        self.preset_name = presets[n - 2].clone();
                    }
                }
                _ => {}
            }
            let preset_id = self.id("preset");
            let r = field(ui, theme, preset_id, &mut self.preset_name, 170.0, "Preset name", false);
            let name = self.preset_name.trim().to_owned();
            let save = ui.add_enabled_ui(!name.is_empty(), |ui| find_dlg::plain_button(ui, theme, "Save").on_hover_text("Saves these fields under this name")).inner;
            if save.clicked() || (r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !name.is_empty()) {
                action = Some(Action::SavePreset(name.clone()));
            }
            if ui.add_enabled_ui(presets.contains(&name), |ui| find_dlg::plain_button(ui, theme, "Delete")).inner.clicked() {
                action = Some(Action::DeletePreset(name));
            }
        });
        if self.opts != before {
            self.changed();
        }
        // What is wrong with a field, or what can be typed.
        ui.add_space(6.0);
        match &error {
            Some(e) => {
                let which = match e.field {
                    Field::Name => "New name",
                    Field::Ext => "Extension",
                    Field::Find => "Find",
                };
                let at = e.at.map(|a| format!(" (at character {})", a + 1)).unwrap_or_default();
                ui.label(RichText::new(format!("{which}{at}: {}", e.message)).size(12.5).color(theme.error));
            }
            None => {
                let keys: Vec<&str> = self.columns.iter().filter(|c| !c.kind.is_derived()).map(|c| c.key.as_str()).collect();
                let help = format!(
                    "[N] name  ·  [E] extension  ·  [N2-5] [N-3,2] [N3-] characters  ·  [C] [C:3] [C10+5:3] counter  ·  [P] folder  ·  [U] [L] [F] [n] case  ·  [=key] column: {}  ·  [[ a [",
                    keys.join(", ")
                );
                ui.add(egui::Label::new(RichText::new(help).size(12.0).color(theme.muted)).wrap());
            }
        }
        action
    }

    /// The rows: old name, new name, what is wrong; and the counts.
    fn list(&mut self, ui: &mut Ui, theme: &Theme) {
        let ctx = ui.ctx().clone();
        let n = self.rows.len();
        // Status line (above the list, so it stays put).
        let c = self.preview.counts;
        ui.horizontal(|ui| {
            let mut parts = vec![if c.renamed == 1 { "1 to rename".to_owned() } else { format!("{} to rename", c.renamed) }];
            if c.unchanged > 0 {
                parts.push(format!("{} unchanged", c.unchanged));
            }
            if c.unticked > 0 {
                parts.push(format!("{} unticked", c.unticked));
            }
            if c.waiting > 0 {
                parts.push(format!("{} waiting for column values", c.waiting));
            }
            ui.label(RichText::new(parts.join("  ·  ")).color(theme.text));
            if c.problems > 0 {
                let p = if c.problems == 1 { "1 problem".to_owned() } else { format!("{} problems", c.problems) };
                ui.label(RichText::new(format!("·  {p}")).color(theme.error));
                let label = if c.problems == 1 { "Untick 1 problem row".to_owned() } else { format!("Untick {} problem rows", c.problems) };
                if ui.link(label).clicked() {
                    for (r, o) in self.rows.iter_mut().zip(&self.preview.rows) {
                        if matches!(o.state, State::Problem(_)) {
                            r.ticked = false;
                        }
                    }
                    self.dirty = true;
                }
            }
            for (label, count) in &self.preview.missing {
                ui.label(RichText::new(format!("·  {count} without {label}")).color(theme.muted));
            }
        });
        ui.add_space(4.0);
        // Header.
        let w = ui.available_width();
        let tick_w = 26.0;
        let col = ((w - tick_w) * 0.5).floor();
        let (head, _) = ui.allocate_exact_size(vec2(w, 20.0), Sense::hover());
        let font = FontId::proportional(12.5);
        ui.painter().text(egui::pos2(head.left() + tick_w, head.center().y), Align2::LEFT_CENTER, "Name", font.clone(), theme.muted);
        ui.painter().text(egui::pos2(head.left() + tick_w + col, head.center().y), Align2::LEFT_CENTER, "New name", font.clone(), theme.muted);
        ui.painter().hline(head.x_range(), head.bottom(), Stroke::new(1.0, theme.border));
        // Keys, when the list has the keyboard.
        let typing = ctx.memory(|m| m.focused()).is_some();
        if self.list_focus && !typing && self.editing.is_none() && n > 0 {
            let (up, down, alt_up, alt_down, space, f2, del, home, end) = ctx.input_mut(|i| {
                (
                    i.consume_key(Modifiers::NONE, Key::ArrowUp),
                    i.consume_key(Modifiers::NONE, Key::ArrowDown),
                    i.consume_key(Modifiers::ALT, Key::ArrowUp),
                    i.consume_key(Modifiers::ALT, Key::ArrowDown),
                    i.consume_key(Modifiers::NONE, Key::Space),
                    i.consume_key(Modifiers::NONE, Key::F2),
                    i.consume_key(Modifiers::NONE, Key::Delete),
                    i.consume_key(Modifiers::NONE, Key::Home),
                    i.consume_key(Modifiers::NONE, Key::End),
                )
            });
            let before = self.cursor;
            if up {
                self.cursor = self.cursor.saturating_sub(1);
            }
            if down {
                self.cursor = (self.cursor + 1).min(n - 1);
            }
            if home {
                self.cursor = 0;
            }
            if end {
                self.cursor = n - 1;
            }
            if alt_up && self.cursor > 0 {
                self.move_row(self.cursor, self.cursor - 1);
                self.cursor -= 1;
            }
            if alt_down && self.cursor + 1 < n {
                self.move_row(self.cursor, self.cursor + 2);
                self.cursor += 1;
            }
            if space {
                self.rows[self.cursor].ticked ^= true;
                self.dirty = true;
            }
            if f2 {
                self.start_edit(self.cursor);
            }
            if del && self.rows[self.cursor].manual.take().is_some() {
                self.dirty = true;
            }
            if self.cursor != before {
                self.scroll_to_cursor = true;
            }
        }
        // Rows.
        let list_rect = ui.available_rect_before_wrap();
        let offset_id = self.id("offset");
        let mut area = egui::ScrollArea::vertical().id_salt(self.id("list")).auto_shrink([false, false]);
        if std::mem::take(&mut self.scroll_to_cursor) {
            let row_with_gap = ROW_H + ui.spacing().item_spacing.y;
            let top = self.cursor as f32 * row_with_gap;
            let offset = ctx.data(|d| d.get_temp::<f32>(offset_id)).unwrap_or(0.0);
            let view = list_rect.height() - row_with_gap;
            if top < offset {
                area = area.vertical_scroll_offset(top);
            } else if top > offset + view {
                area = area.vertical_scroll_offset(top - view);
            }
        }
        let edit_id = self.id("edit");
        let mut clicked_row = None;
        let mut double = None;
        let mut drag_end = None;
        let out = area.show_rows_autoscroll(ui, ROW_H, n, |ui, range| {
            for i in range {
                let (rect, resp) = ui.allocate_exact_size(vec2(w, ROW_H), Sense::click_and_drag());
                let row = &self.rows[i];
                let out = self.preview.rows.get(i);
                let p = ui.painter_at(rect);
                if i == self.cursor {
                    theme.fill(&p, rect, 3.0, if self.list_focus { theme.selection } else { theme.selection_inactive });
                } else if resp.hovered() {
                    p.rect_filled(rect, 3.0, theme.hover);
                }
                // Tick box.
                let tick = Rect::from_center_size(egui::pos2(rect.left() + 11.0, rect.center().y), vec2(13.0, 13.0));
                p.rect_stroke(tick, 2.0, Stroke::new(1.0, theme.muted), egui::StrokeKind::Inside);
                if row.ticked {
                    let a = tick.shrink(3.0);
                    p.line_segment([a.left_center(), egui::pos2(a.left() + a.width() * 0.4, a.bottom())], Stroke::new(1.6, theme.accent));
                    p.line_segment([egui::pos2(a.left() + a.width() * 0.4, a.bottom()), a.right_top()], Stroke::new(1.6, theme.accent));
                }
                let tick_hit = resp.clicked() && resp.interact_pointer_pos().is_some_and(|pos| pos.x < rect.left() + tick_w);
                let dim = !row.ticked || out.is_some_and(|o| o.state == State::Unchanged);
                let name_color = if dim { theme.muted } else { theme.text };
                let font = FontId::proportional(13.0);
                let old_rect = Rect::from_min_max(egui::pos2(rect.left() + tick_w, rect.top()), egui::pos2(rect.left() + tick_w + col - 8.0, rect.bottom()));
                ui.painter_at(old_rect).text(egui::pos2(old_rect.left(), rect.center().y), Align2::LEFT_CENTER, &row.name, font.clone(), name_color);
                let new_rect = Rect::from_min_max(egui::pos2(rect.left() + tick_w + col, rect.top()), rect.right_bottom());
                // Editing this row's new name.
                if let Some((ei, text)) = &mut self.editing {
                    if *ei == i {
                        let boxed = new_rect.shrink2(vec2(0.0, 1.0));
                        ui.painter().rect(boxed.expand2(vec2(4.0, 0.0)), 3.0, theme.panel, Stroke::new(1.5, theme.accent), egui::StrokeKind::Inside);
                        let r = centered_text(ui, theme, edit_id, boxed.shrink2(vec2(2.0, 0.0)), text, "", font.clone());
                        if std::mem::take(&mut self.edit_focus) {
                            r.request_focus();
                        }
                        if r.lost_focus() {
                            // Typed, unless it is what the pattern gives anyway.
                            let (ei, text) = self.editing.take().unwrap_or_default();
                            let pattern = self.preview.rows.get(ei).map(|o| o.new.as_str());
                            let r = &mut self.rows[ei];
                            if r.manual.is_some() || Some(text.as_str()) != pattern {
                                r.manual = Some(text);
                            }
                            r.ticked = true;
                            self.dirty = true;
                        }
                        continue;
                    }
                }
                let np = ui.painter_at(new_rect);
                let (text, color) = match out.map(|o| &o.state) {
                    None => (String::new(), theme.muted),
                    Some(State::Waiting) => ("…".to_owned(), theme.muted),
                    Some(State::Unticked) => ("(not renamed)".to_owned(), theme.muted),
                    Some(State::Unchanged) => (out.map_or(String::new(), |o| o.new.clone()), theme.muted),
                    Some(State::Renamed) => (out.map_or(String::new(), |o| o.new.clone()), theme.text),
                    Some(State::Problem(_)) => (out.map_or(String::new(), |o| o.new.clone()), theme.error),
                };
                let manual = row.manual.is_some();
                let shown = if manual { format!("✎ {text}") } else { text };
                np.text(egui::pos2(new_rect.left(), rect.center().y), Align2::LEFT_CENTER, shown, font.clone(), color);
                if let Some(State::Problem(why)) = out.map(|o| &o.state) {
                    resp.clone().on_hover_text(why.clone());
                    let g = np.layout_no_wrap(format!("⚠ {why}"), FontId::proportional(12.0), theme.error);
                    let x = (new_rect.right() - g.size().x - 4.0).max(new_rect.left() + new_rect.width() * 0.45);
                    let bg = Rect::from_min_max(egui::pos2(x - 6.0, rect.top() + 1.0), egui::pos2(new_rect.right(), rect.bottom() - 1.0));
                    np.rect_filled(bg, 2.0, theme.raised);
                    np.galley(egui::pos2(x, rect.center().y - g.size().y / 2.0), g, theme.error);
                }
                if tick_hit {
                    self.rows[i].ticked ^= true;
                    self.dirty = true;
                }
                if resp.clicked() || resp.drag_started() {
                    clicked_row = Some(i);
                }
                if resp.double_clicked() && !tick_hit {
                    double = Some(i);
                }
                if resp.drag_started() {
                    self.drag = Some((i, i));
                }
                if let (Some((from, _)), Some(pos)) = (self.drag, ctx.pointer_interact_pos()) {
                    if resp.dragged() || from == i {
                        let row_with_gap = ROW_H + ui.spacing().item_spacing.y;
                        let first = rect.top() - i as f32 * row_with_gap;
                        let to = (((pos.y - first) / row_with_gap) + 0.5).floor().clamp(0.0, n as f32) as usize;
                        self.drag = Some((from, to));
                    }
                }
                if resp.drag_stopped() {
                    drag_end = self.drag.take();
                }
            }
        });
        ctx.data_mut(|d| d.insert_temp(offset_id, out.state.clamped_offset().y));
        // Where a dragged row would go.
        if let Some((from, to)) = self.drag {
            if to != from && to != from + 1 {
                let row_with_gap = ROW_H + ui.spacing().item_spacing.y;
                let y = out.inner_rect.top() + to as f32 * row_with_gap - out.state.clamped_offset().y - 1.0;
                if out.inner_rect.y_range().contains(y) {
                    ui.painter().hline(out.inner_rect.x_range(), y, Stroke::new(2.0, theme.accent));
                }
            }
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
        }
        if let Some((from, to)) = drag_end {
            if to != from && to != from + 1 {
                self.move_row(from, to);
                self.cursor = if to > from { to - 1 } else { to };
            }
        }
        if let Some(i) = clicked_row {
            self.cursor = i;
            self.list_focus = true;
            ctx.memory_mut(|m| {
                if let Some(f) = m.focused() {
                    m.surrender_focus(f);
                }
            });
        }
        if let Some(i) = double {
            self.start_edit(i);
        }
        // A click elsewhere takes the keyboard from the list.
        if ctx.input(|i| i.pointer.any_pressed()) && clicked_row.is_none() && !out.inner_rect.contains(ctx.pointer_interact_pos().unwrap_or_default()) {
            self.list_focus = false;
        }
        if ctx.memory(|m| m.focused()).is_some_and(|f| f != edit_id) {
            self.list_focus = false;
        }
    }

    fn start_edit(&mut self, i: usize) {
        if i >= self.rows.len() {
            return;
        }
        let text = self.preview.rows.get(i).map_or_else(|| self.rows[i].name.clone(), |o| if o.state == State::Waiting { self.rows[i].name.clone() } else { o.new.clone() });
        self.editing = Some((i, text));
        self.edit_focus = true;
        self.cursor = i;
    }

    /// Moves row `from` to before row `to` (`to` may be the end).
    fn move_row(&mut self, from: usize, to: usize) {
        if from >= self.rows.len() || to > self.rows.len() || to == from || to == from + 1 {
            return;
        }
        let row = self.rows.remove(from);
        let entry = self.entries.remove(from);
        let at = if to > from { to - 1 } else { to };
        self.rows.insert(at, row);
        self.entries.insert(at, entry);
        if self.preview.rows.len() > from {
            let o = self.preview.rows.remove(from);
            self.preview.rows.insert(at.min(self.preview.rows.len()), o);
        }
        self.dirty = true;
    }

    /// Running or ended: progress, the question, the summary.
    fn progress(&mut self, ui: &mut Ui, theme: &Theme, action: &mut Option<Action>) {
        let verb = if self.undo_of.is_some() { "Undoing" } else { "Renaming" };
        let Some(run) = &self.run else {
            if let Stage::Done(s) = &self.stage {
                if let Some(e) = &s.error {
                    dialog::heading(ui, theme, "Can't undo");
                    ui.add(egui::Label::new(RichText::new(e).color(theme.error)).wrap());
                }
            }
            return;
        };
        let total = run.steps.len().max(1);
        let done = run.done_count();
        let all_id = self.id("for-all");
        match &mut self.stage {
            Stage::Done(s) => {
                let past = if self.undo_of.is_some() { "renamed back" } else { "renamed" };
                let head = match (s.stopped, &s.error) {
                    (_, Some(_)) => "The renames ended with an error".to_owned(),
                    (true, None) => "Stopped".to_owned(),
                    (false, None) => format!("{} {past}", plural(s.renamed, "item", "items")),
                };
                dialog::heading(ui, theme, &head);
                dialog::context_box(ui, theme, &self.dir, self.dir_icon);
                ui.add_space(8.0);
                if let Some(e) = &s.error {
                    ui.add(egui::Label::new(RichText::new(e).color(theme.error)).wrap());
                }
                let mut lines = vec![format!("{} {past}", plural(s.renamed, "item", "items"))];
                if s.not_renamed > 0 {
                    lines.push(format!("{} not renamed", plural(s.not_renamed, "item", "items")));
                }
                for l in lines {
                    ui.label(RichText::new(l).color(theme.text));
                }
                if !s.stuck.is_empty() {
                    ui.add_space(6.0);
                    ui.add(egui::Label::new(RichText::new(format!(
                        "Left under a temporary name, as both their names are taken now: {}",
                        s.stuck.join(", ")
                    )).color(theme.error)).wrap());
                }
                if s.renamed > 0 && self.log_key.is_some() {
                    ui.add_space(6.0);
                    ui.label(RichText::new("Undo multi-rename (Ctrl+Shift+M or the command palette) puts the names back.").size(12.5).color(theme.muted));
                }
            }
            stage => {
                let title = if matches!(stage, Stage::Stopping) { "Stopping…".to_owned() } else { format!("{verb}…") };
                dialog::heading(ui, theme, &title);
                dialog::context_box(ui, theme, &self.dir, self.dir_icon);
                ui.add_space(10.0);
                let frac = done as f32 / total as f32;
                ui.add(egui::ProgressBar::new(frac).desired_height(8.0));
                ui.add_space(4.0);
                let current = run.req_step.or((run.next < run.steps.len()).then_some(run.next)).and_then(|i| run.steps.get(i));
                let mut text = format!("{done} of {}", plural(total, "rename", "renames"));
                if let Some(s) = current {
                    if !plan::is_temp(&s.from) && !plan::is_temp(&s.to) {
                        text.push_str(&format!("  ·  {} → {}", s.from, s.to));
                    }
                }
                ui.label(RichText::new(text).color(theme.muted));
                if let Stage::Asking(q) = stage {
                    ui.add_space(12.0);
                    egui::Frame::NONE.fill(theme.panel).stroke(Stroke::new(1.0, theme.border)).corner_radius(6).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(egui::Label::new(RichText::new(&q.message).color(theme.text)).wrap());
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            for c in &q.choices {
                                if find_dlg::plain_button(ui, theme, &c.label).clicked() {
                                    *action = Some(Action::Answer { q: q.q, choice: c.key.clone(), all: q.for_all });
                                }
                            }
                            if q.all_allowed {
                                ui.add_space(12.0);
                                find_dlg::checkbox(ui, theme, all_id, &mut q.for_all, "Do the same for the rest", None, true, None);
                            }
                        });
                    });
                }
            }
        }
    }
}

fn counter_texts(o: &Options) -> [String; 3] {
    [o.counter.start.to_string(), o.counter.step.to_string(), o.counter.digits.to_string()]
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

fn label(ui: &mut Ui, theme: &Theme, text: &str, width: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::hover());
    ui.painter().text(egui::pos2(rect.left(), rect.center().y), Align2::LEFT_CENTER, text, FontId::proportional(13.0), theme.muted);
}

/// Words between the fields of a row (as Find files').
fn words(ui: &mut Ui, theme: &Theme, s: &str) {
    ui.label(RichText::new(s).size(13.5).color(theme.text));
}

/// Height of the dialog's fields (as Find files').
const FIELD_H: f32 = find_dlg::FIELD_H;

/// A one-line field `width` wide, as Find files' fields are; red-edged
/// when what it holds is wrong.
fn field(ui: &mut Ui, theme: &Theme, id: Id, text: &mut String, width: f32, hint: &str, wrong: bool) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::hover());
    let focused = ui.memory(|m| m.has_focus(id));
    find_dlg::field_frame(ui, rect, theme, focused);
    if wrong {
        ui.painter().rect_stroke(rect, 6.0, Stroke::new(1.5, theme.error), egui::StrokeKind::Inside);
    }
    let pad = find_dlg::FIELD_PAD;
    find_dlg::text_in(ui, theme, id, rect, text, rect.left() + pad, rect.right() - pad, hint, theme.text, true)
}

/// A frameless text edit in the vertical middle of `rect` (as Find files'
/// fields are): its line exactly as tall as the font's, with no margin.
fn centered_text(ui: &mut Ui, theme: &Theme, id: Id, rect: Rect, text: &mut String, hint: &str, font: FontId) -> egui::Response {
    let h = ui.fonts_mut(|f| f.layout_no_wrap("Ag".to_owned(), font.clone(), theme.text).size().y);
    let top = (rect.center().y - h / 2.0).round();
    let line = Rect::from_min_max(egui::pos2(rect.left(), top), egui::pos2(rect.right(), top + h));
    let mut line_ui = ui.new_child(egui::UiBuilder::new().max_rect(line));
    egui::TextEdit::singleline(text)
        .id(id)
        .font(font.clone())
        .text_color(theme.text)
        .hint_text(RichText::new(hint).font(font).color(theme.faint))
        .frame(egui::Frame::NONE)
        .margin(egui::Margin::ZERO)
        .desired_width(line.width())
        .show(&mut line_ui)
        .response
        .response
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcmd_protocol::{ColumnType, Kind};

    fn info() -> PluginInfo {
        PluginInfo {
            props: Vec::new(),
            layouts: Vec::new(),
            root_item_icon: None,
            root_columns: Vec::new(),
            name: "Test".into(),
            version: None,
            protocol: 1,
            sep: "/".into(),
            home: "/".into(),
            root_name: None,
            root_icon: None,
            columns: vec![
                ColumnDef::new("name", "Name", ColumnType::Name),
                ColumnDef::new("size", "Size", ColumnType::Size),
            ],
            ops: vec![],
            names: NameRules::basic("/"),
            local: false,
            container: None,
            package: None,
            contribution: None,
            roles: Vec::new(),
            actions: Vec::new(),
        }
    }

    fn entry(name: &str) -> Entry {
        Entry { name: name.into(), kind: Kind::File, hidden: false, link: false, values: vec![Value::Int(5)] }
    }

    fn window(names: &[&str], opts: Options) -> MultiRename {
        let info = info();
        let mut w = MultiRename::new(Setup {
            id: 1,
            plugin: 0,
            log_key: None,
            dir: "/d".into(),
            info: &info,
            items: names.iter().map(|n| (entry(n), None)).collect(),
            others: vec![],
            opts,
        });
        w.changed = Instant::now() - DEBOUNCE * 2;
        w.refresh(&egui::Context::default());
        w
    }

    #[test]
    fn steps_one_at_a_time_with_a_skip() {
        // a→b, b→c, c→d: c first; if c fails and is skipped, the others wait for it.
        let o = Options { name: String::new(), ..Options::default() };
        let mut w = window(&["a", "b", "c"], o);
        for (r, to) in w.rows.iter_mut().zip(["b", "c", "d"]) {
            r.manual = Some(to.into());
        }
        w.dirty = true;
        w.changed = Instant::now() - DEBOUNCE * 2;
        w.refresh(&egui::Context::default());
        assert!(w.preview.ready(), "{:?}", w.preview);
        let steps = w.plan().unwrap();
        w.start(steps, Mode::Steps, None);
        let Poll::Send(i, s) = w.poll() else { panic!() };
        assert_eq!(s, Step::new("c", "d"));
        w.sent(9, Some(i));
        assert!(matches!(w.poll(), Poll::Idle));
        w.step_failed(i, "access denied");
        assert!(matches!(&w.stage, Stage::Asking(q) if q.message.contains("“c” to “d”")));
        w.answered("skip", false);
        assert!(matches!(w.poll(), Poll::Finished));
        let Stage::Done(s) = &w.stage else { panic!() };
        assert_eq!((s.renamed, s.not_renamed), (0, 3));
    }

    #[test]
    fn batch_then_recovery_of_a_temporary_name() {
        let mut w = window(&["a", "b"], Options::default());
        w.rows[0].manual = Some("b".into());
        w.rows[1].manual = Some("a".into());
        w.dirty = true;
        w.changed = Instant::now() - DEBOUNCE * 2;
        w.refresh(&egui::Context::default());
        let steps = w.plan().unwrap();
        assert_eq!(steps.len(), 3);
        let temp = steps[0].to.clone();
        w.start(steps.clone(), Mode::Batch, None);
        w.sent(5, None);
        assert!(matches!(w.poll(), Poll::Idle));
        // The plugin did the first step, then was stopped.
        assert_eq!(w.item_done(&steps[0].from, &steps[0].to), Some(0));
        w.stop();
        w.batch_ended(None);
        // The item under the temporary name goes back.
        let Poll::Send(i, s) = w.poll() else { panic!() };
        assert_eq!(s, Step::new(temp, "a"));
        w.sent(6, Some(i));
        w.step_done(i);
        assert!(matches!(w.poll(), Poll::Finished));
        let Stage::Done(s) = &w.stage else { panic!() };
        assert!(s.stopped && s.stuck.is_empty());
    }
}
