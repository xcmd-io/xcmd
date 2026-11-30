//! The dialog of an operation on items: Delete (F8 / Delete, Shift+Delete),
//! Copy (F5) and Move (F6). It asks first (for Copy and Move: where to), then
//! shows the operation's progress in the same window, asks the plugin's
//! questions (a name clash, a read-only file, a file in use, a drive without
//! a Recycle Bin) and closes when done. Like every dialog it is not modal,
//! and it shows in full what it acts on.
//!
//! Keyboard: Delete's action button has the focus when the dialog opens, so
//! Enter (or Space) confirms; Copy and Move start in the destination field,
//! where Enter starts. Tab moves between fields and buttons; Escape cancels,
//! or stops an operation that is running.

use eframe::egui::{
    self, pos2, vec2, Align2, FontId, Id, Key, Margin, Modifiers, Response, RichText,
    CornerRadius, Sense, Stroke, Ui,
};
use xcmd_protocol::{ask, Choice, ItemInfo};

use crate::dialog::{alt_key, caption, context_box, footer, heading, key_badge, keyed_caption, Button};
use crate::fmt;
use crate::prompt::{name_selection, Check};
use crate::theme::Theme;

/// What the system calls its trash.
pub const TRASH: &str = if cfg!(windows) { "Recycle Bin" } else { "Trash" };
const TO_TRASH: &str = if cfg!(windows) { "Move to Recycle Bin" } else { "Move to Trash" };

/// Width of Copy and Move windows: a name clash has five buttons.
pub const TRANSFER_WIDTH: f32 = 540.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    /// To the trash, or permanently.
    Delete { trash: bool },
    Copy,
    Move,
}

impl Op {
    /// "Copy", "Move", "Delete".
    pub fn verb(self) -> &'static str {
        match self {
            Op::Delete { .. } => "Delete",
            Op::Copy => "Copy",
            Op::Move => "Move",
        }
    }

    /// "copied", "moved", "deleted", "moved to the Recycle Bin".
    pub fn past(self) -> String {
        match self {
            Op::Delete { trash: true } => format!("moved to the {TRASH}"),
            Op::Delete { trash: false } => "deleted".into(),
            Op::Copy => "copied".into(),
            Op::Move => "moved".into(),
        }
    }

    /// "Copied", "Moved", "Deleted".
    pub fn verb_past(self) -> String {
        let p = self.past();
        let mut c = p.chars();
        c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
    }

    pub fn is_transfer(self) -> bool {
        matches!(self, Op::Copy | Op::Move)
    }
}

pub enum Stage {
    /// Waiting for the user to confirm (and, for Copy and Move, to say where).
    Confirm,
    /// The plugin is working.
    Running,
    /// Stop was pressed; waiting for the plugin to stop.
    Stopping,
    /// The plugin asks something and waits.
    Asking(Question),
    /// The operation ended with an error.
    Failed(String),
}

pub struct Question {
    pub q: u64,
    pub kind: String,
    pub message: String,
    pub choices: Vec<Choice>,
    /// The answer may be given for all later questions of this kind.
    pub all_allowed: bool,
    pub for_all: bool,
    /// For a name clash: the item being copied and the one in the way.
    pub src: Option<ItemInfo>,
    pub dst: Option<ItemInfo>,
}

/// What the user did in the dialog.
pub enum OpAction {
    /// Confirmed: start.
    Start,
    /// Closed before starting, or after a failure.
    Close,
    /// Stop the running operation.
    Stop,
    /// Answer question `q`.
    Answer { q: u64, choice: String, all: bool },
}

/// Several items of one folder (else the dialog is about one item).
pub struct Several {
    pub dirs: usize,
    pub files: usize,
    /// The first few names, e.g. "a.txt, b.txt, docs and 9 more".
    pub names: String,
}

impl Several {
    pub fn new(items: &[(String, bool)]) -> Self {
        const SHOWN: usize = 4;
        let dirs = items.iter().filter(|(_, d)| *d).count();
        let names: Vec<&str> = items.iter().take(SHOWN).map(|(n, _)| n.as_str()).collect();
        let more = items.len().saturating_sub(SHOWN);
        let mut text = names.join(", ");
        if more > 0 {
            text.push_str(&format!(" and {more} more"));
        }
        Several { dirs, files: items.len() - dirs, names: text }
    }

    /// "3 folders and 9 files", "2 files".
    pub fn what(&self) -> String {
        match (self.dirs, self.files) {
            (0, f) => fmt::plural(f, "file", "files"),
            (d, 0) => fmt::plural(d, "folder", "folders"),
            (d, f) => format!("{} and {}", fmt::plural(d, "folder", "folders"), fmt::plural(f, "file", "files")),
        }
    }
}

/// Where Copy and Move put the items: a folder, and for a single item the
/// name it gets there.
pub struct Destination {
    pub dir: String,
    /// One item: its name at the destination (starts as its own).
    pub name: Option<String>,
    /// The plugin refused to start (no such folder…); cleared on typing.
    pub error: Option<String>,
    /// A folder that isn't there yet and is created first if it is still
    /// the destination (compare mode: the other side lacks the folder).
    pub creates: Option<String>,
    /// Which field gets the focus next frame (0 folder, 1 name).
    focus: Option<usize>,
    /// Text to select in each field once it exists.
    select: [Option<(usize, usize)>; 2],
    /// One of the fields had the keyboard focus last frame.
    field_focus: bool,
    /// The name field had it.
    name_focus: bool,
    /// Where F2 is in the name's selection cycle (part before the
    /// extension, all, extension).
    cycle: u8,
    is_dir: bool,
}

impl Destination {
    /// Into folder `dir`; `name` for a single item (a folder if `is_dir`).
    /// The name field has the focus, with the part before the extension
    /// selected; with several items, the folder field, all selected.
    pub fn new(dir: String, name: Option<String>, is_dir: bool) -> Self {
        let all = dir.chars().count();
        let stem = name.as_deref().map(|n| name_selection(n, is_dir, 0));
        Destination {
            focus: Some(if name.is_some() { 1 } else { 0 }),
            dir,
            name,
            error: None,
            creates: None,
            select: [Some((0, all)), stem],
            field_focus: false,
            name_focus: false,
            cycle: 0,
            is_dir,
        }
    }

    /// The plugin refused: show why, and go back to the folder field.
    pub fn refused(&mut self, message: String) {
        self.error = Some(message);
        self.focus = Some(0);
    }
}

pub struct OpDialog {
    pub op: Op,
    /// One item: its full path and whether it's a folder. Several: the
    /// folder they are in.
    pub path: String,
    pub is_dir: bool,
    pub several: Option<Several>,
    /// Copy and Move: where to.
    pub dest: Option<Destination>,
    pub stage: Stage,
    pub done: u64,
    pub total: Option<u64>,
    pub bytes: u64,
    pub total_bytes: Option<u64>,
    pub current: Option<String>,
    pub skipped: u64,
    /// Not started yet: other operations on these drives go first.
    pub waiting: Option<String>,
    /// Give the default button the focus next frame.
    focus: bool,
    /// One of our buttons (or fields) had the keyboard focus last frame.
    pub has_focus: bool,
}

impl OpDialog {
    /// One item at `path`, or `several` items in folder `path`.
    pub fn new(op: Op, path: String, is_dir: bool, several: Option<Several>) -> Self {
        OpDialog {
            op,
            path,
            is_dir: is_dir || several.is_some(),
            several,
            dest: None,
            stage: Stage::Confirm,
            done: 0,
            total: None,
            bytes: 0,
            total_bytes: None,
            current: None,
            skipped: 0,
            waiting: None,
            focus: true,
            has_focus: false,
        }
    }

    pub fn with_destination(mut self, dest: Destination) -> Self {
        self.dest = Some(dest);
        self
    }

    pub fn trash(&self) -> bool {
        self.op == Op::Delete { trash: true }
    }

    /// The plugin asks something: show it, with the safest choice focused.
    pub fn ask(&mut self, q: Question) {
        self.stage = Stage::Asking(q);
        self.focus = true;
    }

    /// The plugin refused to start (Copy, Move): back to the form.
    pub fn refused(&mut self, message: String) {
        self.stage = Stage::Confirm;
        (self.done, self.total, self.bytes, self.total_bytes, self.current, self.skipped) = (0, None, 0, None, None, 0);
        self.waiting = None;
        match &mut self.dest {
            Some(d) => d.refused(message),
            None => self.stage = Stage::Failed(message),
        }
    }

    pub fn running_title(&self) -> String {
        if self.waiting.is_some() {
            let what = match self.op {
                Op::Delete { trash: true } => format!("move to the {TRASH}"),
                Op::Delete { trash: false } => "delete".into(),
                Op::Copy => "copy".into(),
                Op::Move => "move".into(),
            };
            return format!("Waiting to {what}");
        }
        match self.op {
            Op::Delete { trash: true } => format!("Moving to the {TRASH}"),
            Op::Delete { trash: false } => "Deleting".into(),
            Op::Copy => "Copying".into(),
            Op::Move => "Moving".into(),
        }
    }

    /// e.g. "12 of 340 items · 1.2 MB of 40 MB", or "Counting… 1 234 items".
    pub fn progress_text(&self) -> String {
        if let Some(w) = &self.waiting {
            return format!("Other operations on {w} go first");
        }
        let mut s = match self.total {
            None => format!("Counting… {}", fmt::plural(self.done as usize, "item", "items")),
            Some(t) => format!("{} of {}", self.done, fmt::plural(t as usize, "item", "items")),
        };
        if let Some(tb) = self.total_bytes.filter(|&b| b > 0) {
            s.push_str(&format!("  ·  {} of {}", fmt::size(self.bytes), fmt::size(tb)));
        }
        if self.skipped > 0 {
            s.push_str(&format!("  ·  {} skipped", self.skipped));
        }
        s
    }

    /// How far along, 0 to 1: by bytes when there are any (copying), else
    /// by items. None while counting.
    fn fraction(&self) -> Option<f32> {
        if self.waiting.is_some() {
            return Some(0.0);
        }
        let total = self.total?;
        if self.op.is_transfer() {
            if let Some(tb) = self.total_bytes.filter(|&b| b > 0) {
                return Some(self.bytes as f32 / tb as f32);
            }
        }
        Some(if total == 0 { 1.0 } else { self.done as f32 / total as f32 })
    }

    /// Draws the contents. `check` judges the destination of Copy and Move
    /// (folder, name): a preview of what will happen, or what's wrong.
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        theme: &Theme,
        own_window: bool,
        check: impl Fn(&str, Option<&str>) -> Check,
    ) -> Option<OpAction> {
        let ctx = ui.ctx().clone();
        if (own_window || self.has_focus) && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            return Some(match self.stage {
                Stage::Confirm | Stage::Failed(_) => OpAction::Close,
                _ => OpAction::Stop,
            });
        }
        ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
        let mut action = None;
        match &mut self.stage {
            Stage::Confirm if self.dest.is_some() => action = self.transfer_form(ui, theme, own_window, &check),
            Stage::Confirm => {
                let this = match &self.several {
                    Some(s) => format!("these {}", s.what()),
                    None if self.is_dir => "this folder and everything in it".to_owned(),
                    None => "this file".to_owned(),
                };
                let title = if self.trash() {
                    format!("Move {this} to the {TRASH}?")
                } else {
                    format!("Delete {this} permanently?")
                };
                heading(ui, theme, &title);
                self.target(ui, theme);
                ui.add_space(10.0);
                let (note, color) = if self.trash() {
                    (format!("You can restore it from the {TRASH}."), theme.muted)
                } else {
                    ("It can't be restored.".to_owned(), theme.error)
                };
                ui.label(RichText::new(note).size(12.5).color(color));
                ui.add_space(16.0);
                let go = if self.trash() { Button::primary(TO_TRASH) } else { Button::danger("Delete") };
                let b = footer(ui, theme, own_window, &[Button::plain("Cancel"), go]);
                if self.focus {
                    b[1].request_focus();
                    self.focus = false;
                }
                self.has_focus = b.iter().any(|r| r.has_focus());
                if b[0].clicked() {
                    action = Some(OpAction::Close);
                } else if b[1].clicked() {
                    action = Some(OpAction::Start);
                }
            }
            Stage::Running | Stage::Stopping | Stage::Asking(_) => {
                let stopping = matches!(self.stage, Stage::Stopping);
                let title = if stopping { "Stopping…".to_owned() } else { format!("{}…", self.running_title()) };
                heading(ui, theme, &title);
                self.target(ui, theme);
                if let Some(d) = &self.dest {
                    ui.add_space(8.0);
                    caption(ui, theme, "To");
                    let to = match &d.name {
                        Some(n) => xcmd_core::path::join(&d.dir, n, &sep_of(&d.dir)),
                        None => d.dir.clone(),
                    };
                    context_box(ui, theme, &to, d.name.is_none() || self.is_dir);
                }
                ui.add_space(12.0);
                progress_bar(ui, theme, self.fraction());
                ui.add_space(6.0);
                ui.label(RichText::new(self.progress_text()).size(12.5).color(theme.muted));
                // What it is working on now (one line, shortened at the end).
                let current = self.current.clone().unwrap_or_default();
                let (line, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
                let galley = crate::panel::elide_end(ui, &current, FontId::proportional(12.5), theme.faint, line.width());
                ui.painter().galley(line.left_top() + vec2(0.0, 2.0), galley, theme.faint);
                ui.add_space(10.0);

                let op = self.op;
                if let Stage::Asking(q) = &mut self.stage {
                    question_box(ui, theme, q, op, own_window || self.has_focus);
                    ui.add_space(14.0);
                    let mut buttons = vec![Button::plain("Stop")];
                    for c in &q.choices {
                        // What destroys something (for good) is red; other choices plain.
                        let danger = c.key == "delete" || c.key == "overwrite";
                        buttons.push(if danger { Button::danger(&c.label) } else { Button::plain(&c.label) });
                    }
                    let b = footer(ui, theme, own_window, &buttons);
                    if self.focus {
                        // The safe choice gets the focus: Skip if offered.
                        let safe = q.choices.iter().position(|c| c.key == "skip").map_or(0, |i| i + 1);
                        b[safe].request_focus();
                        self.focus = false;
                    }
                    self.has_focus = b.iter().any(|r| r.has_focus());
                    if b[0].clicked() {
                        action = Some(OpAction::Stop);
                    }
                    for (i, c) in q.choices.iter().enumerate() {
                        if b[i + 1].clicked() {
                            action = Some(OpAction::Answer { q: q.q, choice: c.key.clone(), all: q.for_all });
                        }
                    }
                } else {
                    ui.add_space(4.0);
                    let b = footer(ui, theme, own_window, &[Button::plain("Stop").enabled(!stopping)]);
                    if self.focus {
                        b[0].request_focus();
                        self.focus = false;
                    }
                    self.has_focus = b[0].has_focus();
                    if b[0].clicked() {
                        action = Some(OpAction::Stop);
                    }
                }
            }
            Stage::Failed(message) => {
                let message = message.clone();
                let past = self.op.past();
                let title = match &self.several {
                    Some(_) => format!("Not everything could be {past}"),
                    None if self.is_dir => format!("The folder could not be {past}"),
                    None => format!("The file could not be {past}"),
                };
                heading(ui, theme, &title);
                self.target(ui, theme);
                ui.add_space(10.0);
                ui.add(egui::Label::new(RichText::new(message.as_str()).size(12.5).color(theme.error)).wrap());
                ui.add_space(16.0);
                let b = footer(ui, theme, own_window, &[Button::plain("Close")]);
                if self.focus {
                    b[0].request_focus();
                    self.focus = false;
                }
                self.has_focus = b[0].has_focus();
                if b[0].clicked() {
                    action = Some(OpAction::Close);
                }
            }
        }
        action
    }

    /// Copy and Move before starting: what, where to, and under what name.
    fn transfer_form(
        &mut self,
        ui: &mut Ui,
        theme: &Theme,
        own_window: bool,
        check: &impl Fn(&str, Option<&str>) -> Check,
    ) -> Option<OpAction> {
        let ctx = ui.ctx().clone();
        let verb = self.op.verb();
        let this = match &self.several {
            Some(s) => format!("these {}", s.what()),
            None if self.is_dir => "this folder".to_owned(),
            None => "this file".to_owned(),
        };
        let field_focus = self.dest.as_ref().is_some_and(|d| d.field_focus);
        // Enter in a field (or with nothing focused) starts; on a button,
        // the button handles it.
        let enter_is_ours = field_focus || (own_window && !self.has_focus);
        let enter = enter_is_ours && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));

        let ours = own_window || self.has_focus;
        let d = self.dest.as_mut().expect("a transfer has a destination");
        // Alt+T, Alt+N: the keyboard to To folder, or to the name there.
        if alt_key(ui, 't', ours) {
            d.focus = Some(0);
        }
        if d.name.is_some() && alt_key(ui, 'n', ours) {
            d.focus = Some(1);
        }
        // F2 in the name field: select the whole name, then the extension.
        if d.name_focus && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F2)) {
            if let Some(n) = &d.name {
                d.cycle = (d.cycle + 1) % 3;
                d.select[1] = Some(name_selection(n, d.is_dir, d.cycle));
            }
        }
        let valid = check(&d.dir, d.name.as_deref());
        if enter && valid.is_ok() {
            return Some(OpAction::Start);
        }
        heading(ui, theme, &format!("{verb} {this}"));
        match &self.several {
            None => context_box(ui, theme, &self.path, self.is_dir),
            Some(s) => {
                caption(ui, theme, "From");
                context_box(ui, theme, &self.path, true);
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(&s.names).size(12.5).color(theme.muted)).wrap());
            }
        }
        ui.add_space(14.0);

        let d = self.dest.as_mut().expect("a transfer has a destination");
        keyed_caption(ui, theme, "To folder", 't');
        let dir_field = text_field(ui, theme, Id::unique("xcmd-dest-dir").with(&self.path), &mut d.dir, &mut d.select[0]);
        let mut fields = vec![dir_field];
        if let Some(name) = &mut d.name {
            ui.add_space(10.0);
            keyed_caption(ui, theme, if d.is_dir { "Folder name there" } else { "File name there" }, 'n');
            fields.push(text_field(ui, theme, Id::unique("xcmd-dest-name").with(&self.path), name, &mut d.select[1]));
        }
        if let Some(i) = d.focus.take() {
            fields[i.min(fields.len() - 1)].request_focus();
        }
        if fields.iter().any(|f| f.changed()) {
            d.error = None;
        }
        let what = format!("{verb} {this}: ");
        ctx.accesskit_node_builder(fields[0].id, |b| b.set_label(format!("{what}to folder")));
        if fields.len() > 1 {
            let label = if d.is_dir { "folder name there" } else { "file name there" };
            ctx.accesskit_node_builder(fields[1].id, |b| b.set_label(format!("{what}{label}")));
        }

        // One line: what's wrong, or what will happen.
        ui.add_space(8.0);
        let problem = match (&d.error, &valid) {
            (Some(e), _) => Some(e.clone()),
            (None, Err(e)) => Some(e.clone()),
            _ => None,
        };
        let creating = d.creates.as_deref().filter(|c| d.dir.trim() == *c).map(|_| "This folder isn't there yet: it will be created first".to_owned());
        let preview = creating.or_else(|| valid.as_ref().ok().cloned().flatten());
        status_line(ui, theme, problem.as_deref(), preview.as_deref(), &self.path);
        ui.add_space(14.0);

        let b = footer(ui, theme, own_window, &[Button::plain("Cancel"), Button::primary(verb).enabled(valid.is_ok())]);
        d.field_focus = fields.iter().any(|f| f.has_focus());
        d.name_focus = fields.get(1).is_some_and(|f| f.has_focus());
        self.has_focus = d.field_focus || b.iter().any(|r| r.has_focus());
        if b[0].clicked() {
            Some(OpAction::Close)
        } else if b[1].clicked() {
            Some(OpAction::Start)
        } else {
            None
        }
    }

    /// What it acts on: the item's full path, or the folder and the names.
    fn target(&self, ui: &mut Ui, theme: &Theme) {
        match &self.several {
            None => context_box(ui, theme, &self.path, self.is_dir),
            Some(s) => {
                caption(ui, theme, if self.op.is_transfer() { "From" } else { "In" });
                context_box(ui, theme, &self.path, true);
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(&s.names).size(12.5).color(theme.muted)).wrap());
            }
        }
    }
}

/// The separator a path uses (for joining a name to it).
fn sep_of(path: &str) -> String {
    if path.contains('\\') && !path.contains('/') { "\\" } else { "/" }.to_owned()
}

/// A one-line text field in an inset frame; the accent border shows the
/// focus. `select` is applied once the field exists.
fn text_field(ui: &mut Ui, theme: &Theme, id: Id, text: &mut String, select: &mut Option<(usize, usize)>) -> Response {
    crate::dialog::text_field(ui, theme, id, text, select, false)
}

/// The line under a form: a problem (red, with a mark), or a preview.
fn status_line(ui: &mut Ui, theme: &Theme, problem: Option<&str>, preview: Option<&str>, key: &str) {
    let (line, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
    let painter = ui.painter();
    match problem {
        Some(msg) => {
            let c = pos2(line.left() + 7.0, line.center().y);
            painter.circle_filled(c, 7.0, theme.error);
            painter.text(c, Align2::CENTER_CENTER, "!", FontId::proportional(11.0), theme.raised);
            let galley =
                ui.fonts_mut(|f| f.layout(msg.to_owned(), FontId::proportional(12.5), theme.error, line.width() - 20.0));
            painter.galley(pos2(line.left() + 20.0, line.center().y - 8.0), galley, theme.error);
            ui.ctx().accesskit_node_builder(Id::unique("xcmd-op-status").with(key), |b| {
                b.set_role(egui::accesskit::Role::Status);
                b.set_live(egui::accesskit::Live::Polite);
                b.set_label(msg.to_owned());
            });
        }
        None => {
            if let Some(p) = preview {
                let galley = ui.fonts_mut(|f| f.layout(p.to_owned(), FontId::proportional(12.5), theme.muted, line.width()));
                painter.galley(pos2(line.left(), line.center().y - 8.0), galley, theme.muted);
            }
        }
    }
}

/// A thin bar; `None` while the total isn't known (counting).
fn progress_bar(ui: &mut Ui, theme: &Theme, fraction: Option<f32>) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(3), theme.border);
    match fraction {
        Some(f) => {
            let mut fill = rect;
            fill.set_width((rect.width() * f.clamp(0.0, 1.0)).max(6.0));
            p.rect_filled(fill, CornerRadius::same(3), theme.accent);
        }
        None => {
            // Not known yet: a short segment sweeping across.
            let t = ui.input(|i| i.time) as f32;
            let w = rect.width() * 0.25;
            let x = rect.left() + (rect.width() + w) * (t * 0.6).fract() - w;
            let seg = egui::Rect::from_min_max(
                egui::pos2(x.max(rect.left()), rect.top()),
                egui::pos2((x + w).min(rect.right()), rect.bottom()),
            );
            p.rect_filled(seg, CornerRadius::same(3), theme.accent);
            ui.ctx().request_repaint();
        }
    }
}

/// "12 KB, 2024-03-03 14:02".
fn describe(i: &ItemInfo) -> String {
    let when = fmt::time(i.modified);
    match (i.is_dir, i.size) {
        (true, _) => format!("Folder, {when}"),
        (false, Some(s)) if when.is_empty() => fmt::size(s),
        (false, Some(s)) => format!("{}, {when}", fmt::size(s)),
        (false, None) => when,
    }
}

/// How the item being copied compares with the one in the way.
fn compare(src: &ItemInfo, dst: &ItemInfo) -> Option<&'static str> {
    match (src.modified, dst.modified) {
        (Some(s), Some(d)) if s > d => Some("newer"),
        (Some(s), Some(d)) if s < d => Some("older"),
        (Some(_), Some(_)) if src.size == dst.size => Some("same date and size"),
        (Some(_), Some(_)) => Some("same date"),
        _ => None,
    }
}

/// The plugin's question, in a box with a coloured edge, the two items of a
/// name clash side by side, and "for all".
/// `ours`: the dialog's window, or it has the keyboard (for Alt+D).
fn question_box(ui: &mut Ui, theme: &Theme, q: &mut Question, op: Op, ours: bool) {
    let edge = if q.kind == ask::ERROR { theme.error } else { theme.accent };
    let mut spoken = q.message.clone();
    let inner = egui::Frame::NONE
        .fill(theme.panel)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(6)
        .inner_margin(Margin { left: 14, right: 10, top: 10, bottom: 10 })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(RichText::new(&q.message).size(13.5).color(theme.text)).wrap());
            if let (Some(src), Some(dst)) = (&q.src, &q.dst) {
                ui.add_space(8.0);
                let mine = if op == Op::Move { "Moving" } else { "Copying" };
                let note = compare(src, dst);
                egui::Grid::new(Id::unique("xcmd-clash").with(q.q)).num_columns(2).spacing(vec2(12.0, 4.0)).show(ui, |ui| {
                    ui.label(RichText::new(mine).size(12.5).color(theme.muted));
                    let mut text = describe(src);
                    if let Some(n) = note {
                        text.push_str(&format!("  ({n})"));
                    }
                    ui.label(RichText::new(&text).size(12.5).color(theme.text));
                    spoken.push_str(&format!(" {mine}: {text}."));
                    ui.end_row();
                    ui.label(RichText::new("Existing").size(12.5).color(theme.muted));
                    let text = describe(dst);
                    ui.label(RichText::new(&text).size(12.5).color(theme.text));
                    spoken.push_str(&format!(" Existing: {text}."));
                    ui.end_row();
                });
            }
            if q.all_allowed {
                ui.add_space(8.0);
                // Alt+D checks or unchecks it.
                if alt_key(ui, 'd', ours) {
                    q.for_all = !q.for_all;
                }
                let r = ui.checkbox(&mut q.for_all, RichText::new("Do the same for the rest").size(12.5).color(theme.text));
                key_badge(ui, theme, r.rect.left(), r.rect.center().y, 'd', Some(r.id));
            }
        });
    let r = inner.response.rect;
    ui.painter().rect_filled(
        egui::Rect::from_min_max(r.left_top() + vec2(1.0, 1.0), egui::pos2(r.left() + 4.0, r.bottom() - 1.0)),
        CornerRadius { nw: 5, sw: 5, ne: 0, se: 0 },
        edge,
    );
    ui.ctx().accesskit_node_builder(Id::unique("xcmd-op-question").with(q.q), |b| {
        b.set_role(egui::accesskit::Role::Status);
        b.set_live(egui::accesskit::Live::Assertive);
        b.set_label(spoken);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_clashing_items() {
        let at = |t, size| ItemInfo { is_dir: false, size: Some(size), modified: Some(t) };
        assert_eq!(compare(&at(2, 1), &at(1, 1)), Some("newer"));
        assert_eq!(compare(&at(1, 1), &at(2, 1)), Some("older"));
        assert_eq!(compare(&at(1, 5), &at(1, 5)), Some("same date and size"));
        assert_eq!(compare(&at(1, 5), &at(1, 6)), Some("same date"));
        assert_eq!(describe(&ItemInfo { is_dir: false, size: Some(2048), modified: None }), "2.0 KB");
    }
}
