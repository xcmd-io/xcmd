//! Find files (Alt+F7): a dialog, like New folder's, and the search it
//! starts.
//!
//! Alt+F7 opens the dialog for the active tab, filled in with what was
//! searched for last (in a tab showing a search: with that search). Find
//! closes it and shows the items found in the tab's list, instead of its
//! folder's items, each named with its folder relative to the folder
//! searched (`src\app.rs`), so everything that works on a folder's items
//! works on them (see `app.rs`, which sends an operation once for each
//! folder its items are in). The tab's footer says what was searched for
//! and how far the search got, as it says what a filter shows; a click on
//! it opens the dialog again. In the list, Esc stops a search that runs,
//! and then goes back to the folder searched.
//!
//! A search is a place in the tab's history: going on to a folder and back
//! shows its items again, kept with the folders' listings (see
//! [`SearchSpec`]); once they are no longer kept, the tab offers to search
//! again.
//!
//! Names are read as quick search and the filter read them (see
//! `xcmd_core::search::Query`), names to leave out included. Hidden items
//! are found if the panels show them.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eframe::egui::{
    self, pos2, text::{CCursor, CCursorRange}, vec2, Align2, FontId, Id, Key, Margin, Modifiers, Pos2, Rect, RichText,
    Sense, Stroke, Ui, UiBuilder,
};
use xcmd_core::find::{self, Archives, Content, Criteria, Finder, Root, Slots, Stats, TimeUnit, Unreadable, What};
use xcmd_core::host::{PluginHost, Waker};
use xcmd_core::path;
use xcmd_core::search::{NameFilter, Query};
use xcmd_protocol::Entry;

use crate::dialog;
use crate::fmt;
use crate::theme::Theme;

/// Names searched for before, newest first, offered under the Names field.
pub const HISTORY: usize = 20;
/// Width of the dialog's window.
pub const WIDTH: f32 = 560.0;

/// What was done in the dialog.
pub enum DialogAction {
    /// Search: `criteria` (hidden items: the app sets them), with `names`
    /// as typed (for the history and the tab's name) and `description`,
    /// what is searched for, in words (for the footer). `selected`: only
    /// the items selected in the tab; `form`: the dialog as filled in, to
    /// open it with again.
    Find { criteria: Criteria, names: String, description: String, selected: bool, form: Box<FindDialog> },
    /// Cancel, Esc or the window's close button.
    Cancel,
    /// Shift+Del in the list of names searched before: take this one out
    /// of it (the app keeps the list in the settings).
    Forget(String),
}

/// A search, as asked for: what shows it again from the tab's history,
/// runs it again and opens the dialog with it. Its items are kept, while
/// they are, with the folders' listings under `id`.
#[derive(Clone)]
pub struct SearchSpec {
    /// Tells it from every other search (and keys its items in the cache).
    pub id: u64,
    pub plugin: usize,
    /// The folder searched.
    pub root: String,
    pub criteria: Criteria,
    pub description: String,
    /// Only these items of the folder were searched (In selection).
    pub selection: Option<Vec<Entry>>,
    /// The dialog as it was filled in.
    pub form: FindDialog,
}

/// The unit of a Size field's number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SizeUnit {
    Bytes,
    Kb,
    Mb,
    Gb,
    Tb,
}

impl SizeUnit {
    const ALL: [SizeUnit; 5] = [SizeUnit::Bytes, SizeUnit::Kb, SizeUnit::Mb, SizeUnit::Gb, SizeUnit::Tb];

    fn label(self) -> &'static str {
        match self {
            SizeUnit::Bytes => "bytes",
            SizeUnit::Kb => "KB",
            SizeUnit::Mb => "MB",
            SizeUnit::Gb => "GB",
            SizeUnit::Tb => "TB",
        }
    }
}

/// "Modified": when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    Any,
    /// Within the last n units.
    Within,
    /// More than n units ago.
    Before,
}

impl When {
    const ALL: [When; 3] = [When::Any, When::Within, When::Before];

    fn label(self) -> &'static str {
        match self {
            When::Any => "Any time",
            When::Within => "Within the last",
            When::Before => "More than",
        }
    }
}

/// The Find files dialog's fields, for tab `uid`.
#[derive(Clone)]
pub struct FindDialog {
    pub uid: u64,
    /// The folder searched.
    pub root: String,
    pub names: String,
    history: Vec<String>,
    /// Up / Down in the Names field: which of `history` it shows (None:
    /// what was typed, kept in `typed`).
    history_pos: Option<usize>,
    typed: String,
    /// The list of names searched before is open under the field.
    history_open: bool,
    /// Select the whole Names field next frame (so typing replaces it).
    select_names: bool,
    /// Put the text cursor at the end of the Names field next frame.
    caret_to_end: bool,
    /// Find: files, folders (at least one of them), in archives too,
    /// in the selected items only (when some are selected).
    files: bool,
    folders: bool,
    archives: bool,
    selected_only: bool,
    /// How many items are selected in the tab (as last drawn).
    selected: usize,
    /// Size and date are open.
    more: bool,
    /// The tab's plugin's files can be read: their contents (and archives) searched.
    archives_ok: bool,
    /// Containing: the text, and its options.
    content: String,
    match_case: bool,
    whole_words: bool,
    content_regex: bool,
    not_containing: bool,
    depth: String,
    /// Size: the numbers (empty: no limit), and their units.
    min_size: String,
    max_size: String,
    min_unit: SizeUnit,
    max_unit: SizeUnit,
    when: When,
    when_n: String,
    when_unit: TimeUnit,
    links: bool,
    /// Why the search can't start (a field that isn't valid).
    error: Option<String>,
    /// Give the keyboard to the Names field next frame.
    focus_names: bool,
    /// A field or button has the keyboard (inside the main window, its
    /// keys are its own then).
    has_focus: bool,
}

impl FindDialog {
    /// The dialog for tab `uid`, to search folder `root`, with `names` in
    /// the Names field (the last ones searched for). `archives_ok`: its
    /// plugin's files can be read (contents and archives searched).
    pub fn new(uid: u64, root: String, names: String, history: Vec<String>, archives_ok: bool) -> Self {
        FindDialog {
            uid,
            root,
            names,
            history,
            history_pos: None,
            typed: String::new(),
            history_open: false,
            select_names: true,
            caret_to_end: false,
            files: true,
            folders: true,
            archives: false,
            selected_only: true,
            selected: 0,
            more: false,
            archives_ok,
            content: String::new(),
            match_case: false,
            whole_words: false,
            content_regex: false,
            not_containing: false,
            depth: String::new(),
            min_size: String::new(),
            max_size: String::new(),
            min_unit: SizeUnit::Mb,
            max_unit: SizeUnit::Mb,
            when: When::Any,
            when_n: String::new(),
            when_unit: TimeUnit::Days,
            links: false,
            error: None,
            focus_names: true,
            has_focus: false,
        }
    }

    /// The dialog as filled in for a search, to change it (for tab `uid`,
    /// with the names searched before now).
    pub fn again(form: &FindDialog, uid: u64, history: Vec<String>) -> Self {
        FindDialog {
            uid,
            history,
            history_pos: None,
            history_open: false,
            select_names: true,
            caret_to_end: false,
            error: None,
            focus_names: true,
            has_focus: false,
            ..form.clone()
        }
    }

    /// One of its fields or buttons has the keyboard.
    pub fn has_focus(&self) -> bool {
        self.has_focus
    }

    /// Alt+F7 with the dialog open: the keyboard to the Names field.
    pub fn focus(&mut self) {
        self.focus_names = true;
        self.select_names = true;
    }

    /// The names searched for before (the app keeps them in the settings).
    pub fn set_history(&mut self, history: Vec<String>) {
        // (Unchanged, as in the dialog it was changed in: where it was stays.)
        if history != self.history {
            self.history = history;
            self.history_pos = None;
        }
    }

    /// Shift+Del in the list: the name it shows as current goes out of the
    /// history. Going through it (↑ ↓), the field shows the next one; what
    /// was typed stays. Returns the name taken out.
    fn forget_current(&mut self) -> Option<String> {
        let i = self.history_pos.or_else(|| self.history.iter().position(|h| *h == self.names))?;
        let name = self.history.remove(i);
        if self.history_pos.is_some() {
            if self.history.is_empty() {
                self.history_pos = None;
                self.names = self.typed.clone();
            } else {
                let p = i.min(self.history.len() - 1);
                self.history_pos = Some(p);
                self.names = self.history[p].clone();
            }
            self.caret_to_end = true;
            self.error = None;
        }
        if self.history.is_empty() {
            self.history_open = false;
        }
        Some(name)
    }

    /// What Containing asks for (None: nothing typed, or files can't be read here).
    fn content_spec(&self) -> Option<Content> {
        (!self.content.is_empty() && self.archives_ok).then(|| Content {
            text: self.content.clone(),
            match_case: self.match_case,
            whole_words: self.whole_words,
            regex: self.content_regex,
            not: self.not_containing,
        })
    }

    /// Only the selected items are searched.
    fn searches_selection(&self) -> bool {
        self.selected_only && self.selected > 0
    }

    /// Everything is as when the dialog first opens (the folder aside).
    fn is_default(&self) -> bool {
        self.names.trim().is_empty()
            && self.files
            && self.folders
            && !self.archives
            && !self.links
            && self.selected_only
            && self.content.is_empty()
            && !self.match_case
            && !self.whole_words
            && !self.content_regex
            && !self.not_containing
            && self.depth.trim().is_empty()
            && self.min_size.trim().is_empty()
            && self.max_size.trim().is_empty()
            && self.when == When::Any
    }

    /// Reset: everything as when the dialog first opens, with no names
    /// (Size and date stay open or closed).
    fn reset(&mut self) {
        let history = std::mem::take(&mut self.history);
        *self = FindDialog { more: self.more, ..FindDialog::new(self.uid, self.root.clone(), String::new(), history, self.archives_ok) };
    }

    /// The Size and date line's summary: `at least 10 MB, modified in the
    /// last 7 days`, or `any size, any time`.
    fn size_date_summary(&self) -> String {
        let (a, b) = (self.min_size.trim(), self.max_size.trim());
        let size = match (a.is_empty(), b.is_empty()) {
            (true, true) => "any size".to_owned(),
            (false, true) => format!("at least {a} {}", self.min_unit.label()),
            (true, false) => format!("at most {b} {}", self.max_unit.label()),
            (false, false) => format!("{a} {} to {b} {}", self.min_unit.label(), self.max_unit.label()),
        };
        let n = self.when_n.trim();
        let unit = if n == "1" { self.when_unit.label().trim_end_matches('s') } else { self.when_unit.label() };
        let when = match self.when {
            When::Within if !n.is_empty() => format!("modified in the last {n} {unit}"),
            When::Before if !n.is_empty() => format!("modified more than {n} {unit} ago"),
            _ => "any time".to_owned(),
        };
        format!("{size}, {when}")
    }

    fn id(&self, what: &str) -> Id {
        Id::unique(("xcmd-find-bar", self.uid, what))
    }

    /// Reads the fields. Err with what is wrong. (Hidden items: as the
    /// panels show them; the app sets that.)
    fn criteria(&self) -> Result<Criteria, String> {
        let names = Query::parse(&self.names).map_err(|e| format!("Names: not a valid regular expression ({e})"))?;
        let depth = match self.depth.trim() {
            "" => None,
            d => Some(d.parse::<u32>().map_err(|_| format!("Levels: “{d}” is not a number"))?),
        };
        let size = |n: &str, unit: SizeUnit| {
            let n = n.trim();
            if n.is_empty() {
                return Ok(None);
            }
            find::parse_size(&format!("{n} {}", unit.label())).map_err(|_| format!("Size: “{n}” is not a number"))
        };
        let min_size = size(&self.min_size, self.min_unit)?;
        let max_size = size(&self.max_size, self.max_unit)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let (mut newer_than, mut older_than) = (None, None);
        let ago = || find::time_ago(&self.when_n, self.when_unit, now).map_err(|e| format!("Modified: {e}"));
        match self.when {
            When::Any => {}
            When::Within => newer_than = ago()?,
            When::Before => older_than = ago()?,
        }
        let what = match (self.files, self.folders) {
            (true, false) => What::Files,
            (false, true) => What::Folders,
            _ => What::Any,
        };
        let archives = self.archives && self.archives_ok;
        let content = self.content_spec();
        if let Some(c) = &content {
            c.patterns().map_err(|e| format!("Containing: {e}"))?;
        }
        Ok(Criteria { names, what, depth, min_size, max_size, newer_than, older_than, hidden: false, follow_links: self.links, archives, content })
    }

    /// What the fields search for, in words: `“*.rs | target/” · files
    /// only · 2 levels below · at least 10 KB · modified within the last 7
    /// days · in linked folders`.
    fn describe(&self, criteria: &Criteria) -> String {
        let names = self.names.trim();
        let mut parts = vec![if names.is_empty() { "all names".to_owned() } else { format!("“{names}”") }];
        if let Some(c) = &criteria.content {
            let verb = if c.not { "not containing" } else { "containing" };
            let mut how = Vec::new();
            if c.match_case {
                how.push("match case");
            }
            if c.whole_words {
                how.push("whole words");
            }
            if c.regex {
                how.push("regex");
            }
            let how = if how.is_empty() { String::new() } else { format!(" ({})", how.join(", ")) };
            parts.push(format!("{verb} “{}”{how}", c.text));
        }
        match criteria.what {
            What::Any => {}
            What::Files => parts.push("files only".to_owned()),
            What::Folders => parts.push("folders only".to_owned()),
        }
        if criteria.archives {
            parts.push("in archives too".to_owned());
        }
        if self.searches_selection() {
            parts.push(format!("in the {}", fmt::plural(self.selected, "selected item", "selected items")));
        }
        match criteria.depth {
            None => {}
            Some(0) => parts.push("in this folder only".to_owned()),
            Some(1) => parts.push("1 level below".to_owned()),
            Some(n) => parts.push(format!("{n} levels below")),
        }
        match (criteria.min_size, criteria.max_size) {
            (Some(a), Some(b)) => parts.push(format!("{} to {}", fmt::size(a), fmt::size(b))),
            (Some(a), None) => parts.push(format!("at least {}", fmt::size(a))),
            (None, Some(b)) => parts.push(format!("at most {}", fmt::size(b))),
            (None, None) => {}
        }
        let n = self.when_n.trim();
        let unit = if n == "1" { self.when_unit.label().trim_end_matches('s') } else { self.when_unit.label() };
        match self.when {
            When::Any => {}
            When::Within if !n.is_empty() => parts.push(format!("modified within the last {n} {unit}")),
            When::Before if !n.is_empty() => parts.push(format!("modified more than {n} {unit} ago")),
            _ => {}
        }
        if self.links {
            parts.push("in linked folders".to_owned());
        }
        parts.join(" · ")
    }

    /// Down (`older`) / Up in the Names field: the names searched before,
    /// one at a time, in the order the list shows them (newest first); Up
    /// past the newest is what was typed.
    fn step_history(&mut self, older: bool) {
        if self.history.is_empty() {
            return;
        }
        let last = self.history.len() - 1;
        // Starting from what is in the field: if it is one of the names
        // searched before, from there.
        let pos = self.history_pos.or_else(|| self.history.iter().position(|h| *h == self.names));
        if self.history_pos.is_none() {
            self.typed = self.names.clone();
        }
        let next = match (pos, older) {
            (None, true) => Some(0),
            (None, false) => return,
            (Some(p), true) => Some((p + 1).min(last)),
            (Some(0), false) => None,
            (Some(p), false) => Some(p - 1),
        };
        self.history_pos = next;
        self.names = match next {
            Some(p) => self.history[p].clone(),
            None => self.typed.clone(),
        };
        self.caret_to_end = true;
        self.error = None;
    }

    /// Draws the dialog's contents: in its own window (`own_window`), or
    /// inside the main window. `selected`: how many items are selected in
    /// the tab, in the folder searched.
    pub fn ui(&mut self, ui: &mut Ui, theme: &Theme, own_window: bool, selected: usize) -> Option<DialogAction> {
        self.selected = selected;
        let mut action = None;
        let mut focus = false;
        let mut submit = false;
        let names_id = self.id("names");
        let names_focused = ui.memory(|m| m.has_focus(names_id));
        // Keys taken before the fields see them (in the main window: only
        // while the dialog has the keyboard). Esc: closes an open list, or
        // the dialog. Up / Down: the names searched before.
        let ours = own_window || self.has_focus;
        let menus = ["when", "when-unit", "min-unit", "max-unit"].map(|k| self.id(k));
        let menu_open = menus.iter().any(|&m| ui.ctx().data(|d| d.get_temp::<bool>(m)).unwrap_or(false));
        if ours && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            if menu_open {
                ui.ctx().data_mut(|d| {
                    for &m in &menus {
                        d.insert_temp(m, false);
                    }
                });
            } else if self.history_open {
                self.history_open = false;
            } else {
                return Some(DialogAction::Cancel);
            }
        }
        // Shift+Del with the list open: the name it shows as current goes.
        // (On Windows, Shift+Del arrives as Cut, not as a key: that Cut
        // isn't the field's then.)
        if self.history_open {
            let pressed = ui.input_mut(|i| {
                let cut = i.modifiers.shift && !i.modifiers.command && i.events.iter().any(|e| matches!(e, egui::Event::Cut));
                if cut {
                    i.events.retain(|e| !matches!(e, egui::Event::Cut));
                }
                i.consume_key(Modifiers::SHIFT, Key::Delete) || cut
            });
            if pressed {
                if let Some(name) = self.forget_current() {
                    action = Some(DialogAction::Forget(name));
                }
            }
        }
        // (Also with the list open: it shows which one is in the field.)
        if names_focused {
            // As the list shows them: newest at the top, so ↓ goes to older ones.
            if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
                self.step_history(true);
            }
            if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
                self.step_history(false);
            }
        }
        // Alt+C, Alt+W, Alt+R: Containing's toggles, as in the viewer's
        // search. (Where Alt and a letter type a character too, as Option
        // does on a Mac, that character isn't typed.)
        if ours && self.archives_ok {
            for (key, which) in [(Key::C, 0), (Key::W, 1), (Key::R, 2)] {
                if ui.input_mut(|i| i.consume_key(Modifiers::ALT, key)) {
                    ui.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Text(t) if t.chars().count() == 1)));
                    let value = match which {
                        0 => &mut self.match_case,
                        1 => &mut self.whole_words,
                        _ => &mut self.content_regex,
                    };
                    *value = !*value;
                    self.error = None;
                }
            }
        }
        // Alt and a caption's underlined letter: the keyboard to its field,
        // or its checkbox checked or unchecked (and the keyboard to it).
        // Size and date (opened: the keyboard to its first field) and
        // Modified open Size and date first.
        for k in ['n', 't', 'x', 'o', 'f', 'd', 'a', 'l', 'v', 's', 'm'] {
            if !dialog::alt_key(ui, k, ours) {
                continue;
            }
            match k {
                'n' => focus_to(ui, names_id),
                't' if self.archives_ok => focus_to(ui, self.id("content")),
                'x' if self.archives_ok => {
                    self.not_containing = !self.not_containing;
                    focus_to(ui, self.id("not-containing"));
                }
                'o' if selected > 0 => {
                    self.selected_only = !self.selected_only;
                    focus_to(ui, self.id("only-selected"));
                }
                // (Files or folders: one of them at least.)
                'f' if !self.files || self.folders => {
                    self.files = !self.files;
                    focus_to(ui, self.id("files"));
                }
                'd' if !self.folders || self.files => {
                    self.folders = !self.folders;
                    focus_to(ui, self.id("folders"));
                }
                'a' if self.archives_ok => {
                    self.archives = !self.archives;
                    focus_to(ui, self.id("archives"));
                }
                'l' => {
                    self.links = !self.links;
                    focus_to(ui, self.id("links"));
                }
                'v' => focus_to(ui, self.id("depth")),
                's' => {
                    self.more = !self.more;
                    let id = if self.more { self.id("min") } else { self.id("size-date") };
                    focus_to(ui, id);
                }
                'm' => {
                    self.more = true;
                    focus_to(ui, self.id("when").with("button"));
                }
                _ => {}
            }
            self.error = None;
        }
        // Enter is Find: in the fields (see `enter`), with nothing that has
        // the keyboard, and on a checkbox or a toggle too (Space checks
        // those). A dropdown or a button keeps Enter for itself.
        let checks = ["only-selected", "not-containing", "files", "folders", "archives", "links", "case", "words", "regex", "size-date"].map(|k| self.id(k));
        let focused = ui.memory(|m| m.focused());
        let enter_is_find = match focused {
            None => own_window,
            Some(f) => checks.contains(&f),
        };
        if ours && enter_is_find && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            submit = true;
        }
        let enter = |r: &egui::Response| r.lost_focus() && r.ctx.input(|i| i.key_pressed(Key::Enter));
        ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
        const GAP: f32 = 14.0;

        // What is searched, in full; only the items selected, if so.
        dialog::caption(ui, theme, "Search in");
        dialog::context_box(ui, theme, &self.root, true);
        if selected > 0 {
            ui.add_space(8.0);
            let label = format!("Only the {}", fmt::plural(selected, "selected item", "selected items"));
            let id = self.id("only-selected");
            focus |= checkbox(ui, theme, id, &mut self.selected_only, &label, Some('o'), true, None).has_focus();
        }
        ui.add_space(GAP);

        // Names, with the names searched before under its ▾.
        dialog::keyed_caption(ui, theme, "Names", 'n');
        let w = ui.available_width();
        let (r, picked) = self.names_ui(ui, theme, names_id, w);
        if let Some(h) = picked {
            self.names = h;
            self.history_pos = None;
            self.caret_to_end = true;
            self.focus_names = true;
        }
        if std::mem::take(&mut self.focus_names) {
            r.request_focus();
        }
        if r.changed() {
            self.error = None;
            self.history_pos = None;
        }
        focus |= r.has_focus() || self.history_open;
        submit |= enter(&r);
        self.error_under(ui, theme, "Names");
        ui.add_space(GAP);

        // Containing, with its toggles; and Not containing.
        dialog::keyed_caption(ui, theme, "Containing", 't');
        let (f, e) = self.content_ui(ui, theme);
        focus |= f;
        submit |= e;
        ui.add_space(6.0);
        let id = self.id("not-containing");
        focus |= checkbox(ui, theme, id, &mut self.not_containing, "Not containing", Some('x'), self.archives_ok, Some("Files the text is not in")).has_focus();
        self.error_under(ui, theme, "Containing");
        ui.add_space(GAP);

        // What to find, and how deep.
        dialog::caption(ui, theme, "Find");
        let (files, folders) = (self.files, self.folders);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 18.0;
            let id = self.id("files");
            focus |= checkbox(ui, theme, id, &mut self.files, "Files", Some('f'), true, None).has_focus();
            let id = self.id("folders");
            focus |= checkbox(ui, theme, id, &mut self.folders, "Folders", Some('d'), true, None).has_focus();
            let hint = if self.archives_ok { "ZIP and other archives found are searched too, as folders" } else { "Files can't be read here" };
            let id = self.id("archives");
            focus |= checkbox(ui, theme, id, &mut self.archives, "In archives", Some('a'), self.archives_ok, Some(hint)).has_focus();
            let id = self.id("links");
            focus |= checkbox(ui, theme, id, &mut self.links, "In links", Some('l'), true, Some("Folders that are symbolic links (or junctions) are searched too")).has_focus();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let id = self.id("depth");
                let r = field(ui, theme, id, &mut self.depth, LEVELS_W, "all");
                if r.changed() {
                    self.depth.retain(|c| c.is_ascii_digit());
                }
                focus |= r.has_focus();
                submit |= enter(&r);
                words(ui, theme, "Levels below", Some('v'));
            });
        });
        // Files or folders: one of them at least.
        if !self.files && !self.folders {
            (self.files, self.folders) = (files, folders);
        }
        self.error_under(ui, theme, "Levels");
        ui.add_space(GAP);

        // Size and date: a line that opens them, saying what is set.
        let line = ui.cursor().top();
        ui.painter().hline(ui.max_rect().x_range(), line, Stroke::new(1.0_f32, theme.border));
        ui.add_space(6.0);
        let summary = self.size_date_summary();
        let r = disclosure(ui, theme, self.id("size-date"), self.more, "Size and date", 's', &summary);
        focus |= r.has_focus();
        if r.clicked() {
            self.more = !self.more;
        }
        if self.more {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                row_label(ui, theme, "Size", None);
                words(ui, theme, "at least", None);
                let (f, e) = self.size_field(ui, theme, false);
                focus |= f;
                submit |= e;
                ui.add_space(10.0);
                words(ui, theme, "at most", None);
                let (f, e) = self.size_field(ui, theme, true);
                focus |= f;
                submit |= e;
            });
            self.error_under(ui, theme, "Size");
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                row_label(ui, theme, "Modified", Some('m'));
                let options = When::ALL.map(|w| (w, w.label()));
                let id = self.id("when");
                focus |= dropdown(ui, theme, id, &mut self.when, &options, WHEN_W).has_focus();
                if self.when != When::Any {
                    let (f, e) = self.when_field(ui, theme);
                    focus |= f;
                    submit |= e;
                    if self.when == When::Before {
                        words(ui, theme, "ago", None);
                    }
                }
            });
            self.error_under(ui, theme, "Modified");
        }
        ui.add_space(20.0);

        // The footer: Cancel and Find; Reset at its left end when anything
        // differs from the defaults.
        let content_invalid = self.content_spec().is_some_and(|c| c.patterns().is_err());
        let valid = NameFilter::error(&self.names).is_none() && !content_invalid;
        let band = ui.cursor().top();
        let left = ui.max_rect().left();
        let buttons = dialog::footer(ui, theme, own_window, &[dialog::Button::plain("Cancel"), dialog::Button::primary("Find").enabled(valid)]);
        focus |= buttons.iter().any(|b| b.has_focus());
        if buttons[0].clicked() {
            action = Some(DialogAction::Cancel);
        }
        submit |= buttons[1].clicked();
        if !self.is_default() {
            // (Drawn after the footer, which fills its band first.)
            let at = Rect::from_min_size(pos2(left, band + dialog::FOOTER_PAD), dialog::BUTTON);
            let mut reset_ui = ui.new_child(UiBuilder::new().max_rect(at).layout(egui::Layout::left_to_right(egui::Align::Center)));
            let r = plain_button(&mut reset_ui, theme, "Reset").on_hover_text("Everything as when the dialog first opens");
            focus |= r.has_focus();
            if r.clicked() {
                self.reset();
            }
        }

        self.has_focus = focus;
        // (Names that aren't valid: the field says so; Enter does nothing.)
        if submit && action.is_none() && valid {
            match self.criteria() {
                Ok(criteria) => {
                    let names = self.names.trim().to_owned();
                    if !names.is_empty() {
                        self.history.retain(|h| *h != names);
                        self.history.insert(0, names.clone());
                        self.history.truncate(HISTORY);
                    }
                    self.history_pos = None;
                    self.error = None;
                    let description = self.describe(&criteria);
                    let selected = self.searches_selection();
                    action = Some(DialogAction::Find { criteria, names, description, selected, form: Box::new(self.clone()) });
                }
                Err(e) => {
                    // What is wrong is said under its field: open Size and
                    // date if it is there.
                    if e.starts_with("Size") || e.starts_with("Modified") {
                        self.more = true;
                    }
                    self.error = Some(e);
                }
            }
        }
        action
    }

    /// What is wrong with the field (or row) `label`, under it in red: the
    /// error, if it is about that field (it starts with `label:`).
    fn error_under(&self, ui: &mut Ui, theme: &Theme, label: &str) {
        let Some(e) = &self.error else { return };
        let Some(rest) = e.strip_prefix(label).and_then(|r| r.strip_prefix(':')) else { return };
        ui.add_space(5.0);
        ui.add(egui::Label::new(RichText::new(rest.trim()).size(12.5).color(theme.error)).wrap());
    }

    /// Containing's field: the text, with Match case, Whole words and
    /// Regex as toggles at its right end, and what is wrong with the text
    /// (a regular expression that isn't valid) before them, in red.
    /// Whether it has the keyboard, and Enter in its text.
    fn content_ui(&mut self, ui: &mut Ui, theme: &Theme) -> (bool, bool) {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::hover());
        let id = self.id("content");
        let can_read = self.archives_ok;
        field_frame(ui, rect, theme, ui.memory(|m| m.has_focus(id)));
        // The toggles, right to left.
        let mut x = rect.right() - 4.0;
        let mut focus = false;
        for (key, label, hint) in [("regex", ".*", "Regular expression (Alt+R)"), ("words", "ab", "Whole words (Alt+W)"), ("case", "Aa", "Match case (Alt+C)")] {
            let at = Rect::from_center_size(pos2(x - TOGGLE_W / 2.0, rect.center().y), vec2(TOGGLE_W, FIELD_H - 8.0));
            x -= TOGGLE_W + 2.0;
            let tid = self.id(key);
            let value = match key {
                "regex" => &mut self.content_regex,
                "words" => &mut self.whole_words,
                _ => &mut self.match_case,
            };
            focus |= toggle(ui, theme, tid, at, value, label, hint, can_read).has_focus();
        }
        let invalid = self.content_spec().is_some_and(|c| c.patterns().is_err());
        let mut right = x - 6.0;
        if invalid {
            let at = pos2(right, rect.center().y);
            let shown = ui.painter().text(at, Align2::RIGHT_CENTER, "Not a valid pattern yet", FontId::proportional(12.5), theme.error);
            right = shown.left() - 10.0;
        }
        let hint = if can_read { "" } else { "files can't be read here" };
        let color = if invalid { theme.error } else { theme.text };
        let r = text_in(ui, theme, id, rect, &mut self.content, rect.left() + FIELD_PAD, right, hint, color, can_read);
        if r.changed() {
            self.error = None;
        }
        let enter = r.lost_focus() && r.ctx.input(|i| i.key_pressed(Key::Enter));
        (focus || r.has_focus(), enter)
    }

    /// A Size field: its number (only digits and a decimal point or comma
    /// are taken; empty: no limit), with its unit's dropdown at its right
    /// end. Whether it has the keyboard, and Enter in its number.
    fn size_field(&mut self, ui: &mut Ui, theme: &Theme, most: bool) -> (bool, bool) {
        let (id, unit_id) = if most { ("max", "max-unit") } else { ("min", "min-unit") };
        let (id, unit_id) = (self.id(id), self.id(unit_id));
        let (value, unit) = if most { (&mut self.max_size, &mut self.max_unit) } else { (&mut self.min_size, &mut self.min_unit) };
        let options = SizeUnit::ALL.map(|u| (u, u.label()));
        let (r, u) = number_with_unit(ui, theme, id, value, "any", unit_id, unit, &options, SIZE_W, SIZE_UNIT_W);
        if r.changed() {
            value.retain(|c| c.is_ascii_digit() || c == '.' || c == ',');
        }
        (r.has_focus() || u.has_focus(), r.lost_focus() && r.ctx.input(|i| i.key_pressed(Key::Enter)))
    }

    /// Modified's how many, with its unit's dropdown at its right end.
    /// Whether it has the keyboard, and Enter in its number.
    fn when_field(&mut self, ui: &mut Ui, theme: &Theme) -> (bool, bool) {
        let (id, unit_id) = (self.id("when-n"), self.id("when-unit"));
        let options = TimeUnit::ALL.map(|u| (u, u.label()));
        let (r, u) = number_with_unit(ui, theme, id, &mut self.when_n, "", unit_id, &mut self.when_unit, &options, WHEN_N_W, WHEN_UNIT_W);
        if r.changed() {
            self.when_n.retain(|c| c.is_ascii_digit());
        }
        (r.has_focus() || u.has_focus(), r.lost_focus() && r.ctx.input(|i| i.key_pressed(Key::Enter)))
    }

    /// The Names field, `width` wide, with a ▾ at its right end that opens
    /// the names searched before under it. Returns the field's response
    /// and the name picked from the list, if one was.
    fn names_ui(&mut self, ui: &mut Ui, theme: &Theme, id: Id, width: f32) -> (egui::Response, Option<String>) {
        let (field_rect, _) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::hover());
        let focused = ui.memory(|m| m.has_focus(id)) || self.history_open;
        field_frame(ui, field_rect, theme, focused);
        // The ▾ at the right end.
        let chevron_rect = Rect::from_min_max(pos2(field_rect.right() - 26.0, field_rect.top()), field_rect.max);
        let enabled = !self.history.is_empty();
        let chevron = ui.interact(chevron_rect, self.id("chevron"), if enabled { Sense::click() } else { Sense::hover() });
        let color = if !enabled { theme.disabled } else if chevron.hovered() { theme.text } else { theme.muted };
        crate::panel::triangle(ui.painter(), chevron_rect.center(), true, color);
        let chevron = chevron.on_hover_text("Names searched for before (↑ ↓; Shift+Del removes one)");
        // Not valid (a regular expression): said at the right end, in red,
        // as the search box does, and the text is red.
        let invalid = NameFilter::error(&self.names).is_some();
        let mut text_right = chevron_rect.left();
        if invalid {
            let status = "Not a valid pattern yet";
            let at = pos2(chevron_rect.left() - 2.0, field_rect.center().y);
            let shown = ui.painter().text(at, Align2::RIGHT_CENTER, status, FontId::proportional(12.0), theme.error);
            text_right = shown.left() - 10.0;
        }
        let text_rect = text_line(ui, field_rect, field_rect.left() + FIELD_PAD, text_right);
        let edit = egui::TextEdit::singleline(&mut self.names)
            .id(id)
            .font(FontId::proportional(FONT))
            .text_color(if invalid { theme.error } else { theme.text })
            .hint_text(RichText::new("*").size(FONT).color(theme.faint))
            .frame(egui::Frame::NONE)
            .margin(Margin::ZERO)
            // Up / Down are the history's, not for moving the focus.
            .event_filter(egui::EventFilter { tab: false, horizontal_arrows: true, vertical_arrows: true, escape: true })
            .desired_width(text_rect.width());
        // (In a child of its own: the row goes on after the whole field,
        // not after the text's narrower part.)
        let mut line_ui = ui.new_child(UiBuilder::new().max_rect(text_rect));
        // The search box's caret instead of egui's (see `draw_caret`).
        line_ui.visuals_mut().text_cursor.stroke = Stroke::NONE;
        let out = edit.show(&mut line_ui);
        draw_caret(ui, &out, &self.names, field_rect, theme);
        // Selected all (once it has the keyboard: the dialog has just
        // opened), or the cursor at the end (a name picked from the list).
        let select_all = self.select_names && out.response.response.has_focus();
        if select_all {
            self.select_names = false;
        }
        if select_all || std::mem::take(&mut self.caret_to_end) {
            let mut state = out.state;
            let end = CCursor::new(self.names.chars().count());
            let range = if select_all { CCursorRange::two(CCursor::new(0), end) } else { CCursorRange::one(end) };
            state.cursor.set_char_range(Some(range));
            state.store(ui.ctx(), out.response.response.id);
        }
        let field = out.response.response;
        if chevron.clicked() {
            self.history_open = !self.history_open;
            self.focus_names = true; // so ↑ ↓ go through the list
        }
        // The list, under the field (over it, without room under it in the
        // dialog's window) and as wide as it; scrolled if need be.
        let mut picked = None;
        if self.history_open {
            let id = self.id("history");
            let (at, room) = popup_place(ui, id, field_rect);
            let area = egui::Area::new(id)
                .order(egui::Order::Foreground)
                .fixed_pos(at)
                .show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_width(field_rect.width() - 12.0);
                        // As wide as the list (not its longest name), so the
                        // rows span it and the scroll bar is at its edge.
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, true])
                            .max_height((room - 16.0).max(60.0))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                let width = ui.available_width();
                                for (i, h) in self.history.iter().enumerate() {
                                    let current = self.history_pos == Some(i) || *h == self.names;
                                    if list_row(ui, theme, h, current, None, width).clicked() {
                                        picked = Some(h.clone());
                                    }
                                }
                            });
                    });
                });
            remember_popup(ui, id, area.response.rect);
            let outside = ui.input(|i| i.pointer.any_click()) && !area.response.contains_pointer() && !chevron.clicked();
            if picked.is_some() || outside {
                self.history_open = false;
            }
        }
        (field, picked)
    }
}

/// A search whose items the tab shows: running or done, shown again from
/// the tab's history, or (`expired`) no longer kept.
pub struct FindResults {
    pub spec: Arc<SearchSpec>,
    /// While it can still run (not once shown again).
    finder: Option<Finder>,
    pub stats: Stats,
    sep: String,
    /// For each of the finder's roots: its name in the folder searched
    /// (`""`: the folder itself), which the names of what it finds start with.
    prefixes: Vec<String>,
    /// Selected items that are themselves found: shown first.
    seed: Vec<Entry>,
    /// The items found in archives (by their name in the list), and the
    /// archive each is in (its name in the list).
    archived: HashMap<String, String>,
    /// Its end was reported by `poll`.
    ended: bool,
    /// Its items are no longer kept: the tab offers to search again.
    pub expired: bool,
    /// What couldn't be read, as it was when it was put away.
    unreadable: Vec<Unreadable>,
}

/// What is kept of a search put away besides its items (which are kept
/// with the folders' listings).
pub struct KeptSearch {
    stats: Stats,
    archived: HashMap<String, String>,
    unreadable: Vec<Unreadable>,
}

impl FindResults {
    /// Starts search `spec` with `host`: its folder; with a selection, only
    /// those items of it: each is found if it matches, and the folders (and
    /// archives) among them are searched. `archives` opens the archives
    /// found (with `criteria.archives`).
    pub fn start(host: Arc<PluginHost>, spec: Arc<SearchSpec>, archives: Option<Archives>, waker: Waker) -> Self {
        let sep = host.info.sep.clone();
        let (root, criteria) = (&spec.root, &spec.criteria);
        let archives = archives.filter(|_| criteria.archives);
        let (mut roots, mut prefixes, mut seed) = (Vec::new(), Vec::new(), Vec::new());
        let mut search = criteria.clone();
        match &spec.selection {
            None => {
                roots.push(Root::folder(root.clone()));
                prefixes.push(String::new());
            }
            Some(items) => {
                // The selected items are 1 level below the folder.
                search.depth = criteria.depth.map(|d| d.saturating_sub(1));
                let slots = Slots::of(&host.info);
                let below = criteria.depth.is_none_or(|d| d >= 1);
                for e in items {
                    if !criteria.sees(e) {
                        continue;
                    }
                    if criteria.accepts(e, slots) {
                        if criteria.content.is_some() {
                            // Its contents are looked into, by the search.
                            roots.push(Root { path: path::join(root, &e.name, &sep), archive: false, file: Some(e.clone()) });
                            prefixes.push(String::new());
                        } else {
                            seed.push(e.clone());
                        }
                    }
                    let archive = !e.is_dir() && archives.as_ref().is_some_and(|a| (a.is_archive)(&e.name));
                    if (criteria.descends(e, 1) || archive) && below {
                        roots.push(Root { path: path::join(root, &e.name, &sep), archive, file: None });
                        prefixes.push(e.name.clone());
                    }
                }
            }
        }
        let finder = Finder::start_with(host, roots, None, search, archives, waker);
        let stats = finder.stats();
        FindResults {
            spec,
            finder: Some(finder),
            stats,
            sep,
            prefixes,
            seed,
            archived: HashMap::new(),
            ended: false,
            expired: false,
            unreadable: Vec::new(),
        }
    }

    /// Search `spec` shown again from what was kept of it (its items come
    /// from the cache). `sep`: its plugin's.
    pub fn kept(spec: Arc<SearchSpec>, kept: KeptSearch, sep: String) -> Self {
        let KeptSearch { stats, archived, unreadable } = kept;
        FindResults { spec, finder: None, stats, sep, prefixes: Vec::new(), seed: Vec::new(), archived, ended: true, expired: false, unreadable }
    }

    /// Search `spec`, whose items are no longer kept.
    pub fn expired(spec: Arc<SearchSpec>, sep: String) -> Self {
        let stats = Stats::default();
        FindResults { spec, finder: None, stats, sep, prefixes: Vec::new(), seed: Vec::new(), archived: HashMap::new(), ended: true, expired: true, unreadable: Vec::new() }
    }

    /// The tab goes on elsewhere: what is to be kept of it, and the items
    /// it found that the list hasn't taken yet. A search still running
    /// stops; what it found so far is kept, as stopped.
    pub fn put_away(mut self) -> (KeptSearch, Vec<Entry>) {
        let (items, _) = self.poll();
        let unreadable = self.unreadable();
        let mut stats = self.stats;
        if stats.running {
            stats.running = false;
            stats.stopped = true;
        }
        (KeptSearch { stats, archived: self.archived, unreadable }, items)
    }

    /// The archive item `name` of the list is in (its name in the list),
    /// if it is in one.
    pub fn archive_of(&self, name: &str) -> Option<&str> {
        self.archived.get(name).map(String::as_str)
    }

    pub fn is_running(&self) -> bool {
        self.stats.running
    }

    pub fn started(&self) -> std::time::Instant {
        self.finder.as_ref().map_or_else(std::time::Instant::now, |f| f.started)
    }

    pub fn stop(&self) {
        if let Some(f) = &self.finder {
            f.stop();
        }
    }

    /// The folders (and files looked into) that couldn't be read.
    pub fn unreadable(&self) -> Vec<Unreadable> {
        self.finder.as_ref().map_or_else(|| self.unreadable.clone(), Finder::unreadable)
    }

    /// What was found since last time, named with their folder relative to
    /// the folder searched, and whether the search is over now.
    pub fn poll(&mut self) -> (Vec<Entry>, bool) {
        let Some(finder) = &self.finder else { return (Vec::new(), false) };
        let found = finder.take_found();
        self.stats = finder.stats();
        let mut items = std::mem::take(&mut self.seed);
        for f in found {
            let prefix = self.prefixes.get(f.root).map_or("", String::as_str);
            let rel = path::join(prefix, &f.rel, &self.sep);
            let rel = rel.trim_end_matches(self.sep.as_str()); // a root's own items
            let mut e = f.entry;
            e.name = path::join(rel, &e.name, &self.sep);
            if let Some(archive) = f.archive {
                self.archived.insert(e.name.clone(), path::join(prefix, &archive, &self.sep).trim_end_matches(self.sep.as_str()).to_owned());
            }
            items.push(e);
        }
        // (Searching nothing but selected files, it can end before it is first looked at.)
        let ended = !self.stats.running && !std::mem::replace(&mut self.ended, true);
        (items, ended)
    }

    /// How often to look again while it runs.
    pub fn poll_every(&self) -> Option<Duration> {
        self.stats.running.then(|| Duration::from_millis(100))
    }

    /// Folder `dir` (of the same plugin) relative to the folder searched:
    /// what the names of its items start with in the list (`""`: the folder
    /// searched itself). None if it isn't in it.
    pub fn rel(&self, dir: &str) -> Option<String> {
        let root = &self.spec.root;
        if dir == root {
            return Some(String::new());
        }
        let prefix = path::join(root, "", &self.sep);
        dir.strip_prefix(prefix.as_str()).filter(|r| !r.is_empty()).map(str::to_owned)
    }

    /// Whether it runs (and where it is), is done or was stopped.
    pub fn status_text(&self) -> String {
        let s = &self.stats;
        if self.expired {
            "no longer kept".to_owned()
        } else if s.running {
            if s.current.is_empty() { "searching…".to_owned() } else { format!("searching {}…", s.current) }
        } else if s.limited {
            format!("stopped at {} results", find::MAX_RESULTS)
        } else if s.stopped {
            "stopped".to_owned()
        } else {
            "done".to_owned()
        }
    }

    /// For the tab's footer: what was searched for, how many were found,
    /// and whether it runs, is done or was stopped (`Find “*.rs” · files
    /// only: 12 found, done`).
    pub fn footer_text(&self) -> String {
        if self.expired {
            return format!("Find {}: no longer kept", self.spec.description);
        }
        let mut text = format!("Find {}: {} found, {}", self.spec.description, self.stats.found, self.status_text());
        if self.stats.unreadable > 0 {
            text.push_str(&format!(", {}", fmt::plural(self.stats.unreadable, "item couldn't be read", "items couldn't be read")));
        }
        text
    }

    /// For the background tasks: how far it got.
    pub fn progress_text(&self) -> String {
        let s = &self.stats;
        let mut text = format!(
            "{} found · {} in {}",
            s.found,
            fmt::plural(s.items as usize, "item", "items"),
            fmt::plural(s.folders as usize, "folder", "folders")
        );
        if s.running {
            if !s.current.is_empty() {
                text.push_str(&format!(" · {}", s.current));
            }
        } else if s.limited {
            text.push_str(&format!(" · stopped at {} results", find::MAX_RESULTS));
        } else if s.stopped {
            text.push_str(" · stopped");
        } else {
            text.push_str(" · done");
        }
        text
    }
}

/// Text size of the fields, as in the other dialogs.
const FONT: f32 = 14.0;
/// Height of the fields, dropdowns and checkboxes' rows.
pub(crate) const FIELD_H: f32 = 28.0;
/// A row of a dropdown's open list.
const LIST_ROW_H: f32 = 26.0;
/// Where a list row's text starts, without an icon and after one.
const LIST_TEXT_X: f32 = 10.0;
const LIST_ICON_TEXT_X: f32 = 34.0;

/// A row of a dropdown's (or the Names field's) open list, `width` wide:
/// lit when `chosen`, or hovered; `icon` before the text if any, the text
/// ending in … if it doesn't fit (then in full on hover). Clicked: picked.
fn list_row(ui: &mut Ui, theme: &Theme, text: &str, chosen: bool, icon: Option<crate::tabs::RootIcon>, width: f32) -> egui::Response {
    let (row, resp) = ui.allocate_exact_size(vec2(width, LIST_ROW_H), Sense::click());
    let text_x = if icon.is_some() { LIST_ICON_TEXT_X } else { LIST_TEXT_X };
    let p = ui.painter();
    if chosen || resp.hovered() {
        theme.fill(&p, row, 4.0, if chosen { theme.selection } else { theme.hover });
    }
    if let Some(icon) = icon {
        crate::tabs::root_icon(p, pos2(row.left() + 18.0, row.center().y), theme.file_icon, icon);
    }
    let galley = crate::panel::elide_end(ui, text, FontId::proportional(FONT), theme.text, (width - text_x - 8.0).max(0.0));
    let elided = galley.elided;
    ui.painter().galley(pos2(row.left() + text_x, row.center().y - galley.size().y / 2.0), galley, theme.text);
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(egui::accesskit::Role::ListBoxOption);
        b.set_label(text);
        b.set_selected(chosen);
        b.add_action(egui::accesskit::Action::Click);
    });
    if elided { resp.on_hover_text(text) } else { resp }
}
/// Where a command's text starts in a dropdown's list: after its +.
const COMMAND_TEXT_X: f32 = LIST_TEXT_X + 21.0;

/// A command in a dropdown's list (see [`DropItem::Command`]): a + (as the
/// drive menu draws it), then its text.
fn command_row(ui: &mut Ui, theme: &Theme, text: &str, lit: bool, width: f32) -> egui::Response {
    let (row, resp) = ui.allocate_exact_size(vec2(width, LIST_ROW_H), Sense::click());
    let p = ui.painter();
    if lit || resp.hovered() {
        theme.fill(&p, row, 4.0, if lit { theme.selection } else { theme.hover });
    }
    crate::drives::plus_mark(p, pos2(row.left() + LIST_TEXT_X + 5.0, row.center().y), theme);
    let galley = crate::panel::elide_end(ui, text, FontId::proportional(FONT), theme.text, (width - COMMAND_TEXT_X - 8.0).max(0.0));
    let elided = galley.elided;
    ui.painter().galley(pos2(row.left() + COMMAND_TEXT_X, row.center().y - galley.size().y / 2.0), galley, theme.text);
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(egui::accesskit::Role::ListBoxOption);
        b.set_label(text);
        b.add_action(egui::accesskit::Action::Click);
    });
    if elided { resp.on_hover_text(text) } else { resp }
}

/// Room between a field's border and its text.
pub(crate) const FIELD_PAD: f32 = 9.0;
/// Width of the labels before Size and Modified.
const LABEL_W: f32 = 72.0;
/// Levels below's field; a toggle in Containing's field.
const LEVELS_W: f32 = 48.0;
const TOGGLE_W: f32 = 26.0;
/// A Size field, and the unit at its end.
const SIZE_W: f32 = 128.0;
const SIZE_UNIT_W: f32 = 62.0;
/// Modified's dropdown; its how many, and the unit at its end.
const WHEN_W: f32 = 150.0;
const WHEN_N_W: f32 = 140.0;
const WHEN_UNIT_W: f32 = 86.0;

/// Gives widget `id` the keyboard.
fn focus_to(ui: &Ui, id: Id) {
    ui.memory_mut(|m| m.request_focus(id));
}

/// The label before a row of fields (Size, Modified), with the key of
/// the row's first field (shown after it while Alt is held).
fn row_label(ui: &mut Ui, theme: &Theme, text: &str, key: Option<char>) {
    let (rect, _) = ui.allocate_exact_size(vec2(LABEL_W, FIELD_H), Sense::hover());
    let shown = ui.painter().text(pos2(rect.left(), rect.center().y), Align2::LEFT_CENTER, text, FontId::proportional(13.0), theme.muted);
    if let Some(k) = key {
        dialog::key_badge(ui, theme, shown.right() + 4.0, rect.center().y, k, None);
    }
}

/// Words between the fields of a row, with the key of the field they
/// name (shown after them while Alt is held).
fn words(ui: &mut Ui, theme: &Theme, s: &str, key: Option<char>) {
    let r = ui.label(RichText::new(s).size(13.5).color(theme.text));
    if let Some(k) = key {
        dialog::key_badge(ui, theme, r.rect.right() + 2.0, r.rect.center().y, k, None);
    }
}

/// A field's box: filled as the dialogs' fields, with a border that is
/// the accent's while it has the keyboard.
pub(crate) fn field_frame(ui: &Ui, rect: Rect, theme: &Theme, focused: bool) {
    let stroke = if focused { Stroke::new(1.5_f32, theme.accent) } else { Stroke::new(1.0_f32, theme.border) };
    ui.painter().rect(rect, 6.0, theme.panel, stroke, egui::StrokeKind::Inside);
}

/// A text field `width` wide.
fn field(ui: &mut Ui, theme: &Theme, id: Id, text: &mut String, width: f32, hint: &str) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::hover());
    field_frame(ui, rect, theme, ui.memory(|m| m.has_focus(id)));
    text_in(ui, theme, id, rect, text, rect.left() + FIELD_PAD, rect.right() - FIELD_PAD, hint, theme.text, true)
}

/// The text of a field whose box is at `field` (drawn already), from
/// `left` to `right`, in `color`, with the search box's caret.
#[allow(clippy::too_many_arguments)]
pub(crate) fn text_in(ui: &mut Ui, theme: &Theme, id: Id, field: Rect, text: &mut String, left: f32, right: f32, hint: &str, color: egui::Color32, enabled: bool) -> egui::Response {
    text_aligned(ui, theme, id, field, text, left, right, hint, color, enabled, false)
}

/// [`text_in`], against `right` if `right_aligned` (a number before its
/// unit); a click anywhere in the box then gives it the keyboard.
#[allow(clippy::too_many_arguments)]
fn text_aligned(
    ui: &mut Ui,
    theme: &Theme,
    id: Id,
    field: Rect,
    text: &mut String,
    left: f32,
    right: f32,
    hint: &str,
    color: egui::Color32,
    enabled: bool,
    right_aligned: bool,
) -> egui::Response {
    let left = if right_aligned {
        // As wide as what it shows (the hint while empty), at the right.
        let shown = if text.is_empty() { hint } else { text.as_str() };
        let w = ui.fonts_mut(|f| f.layout_no_wrap(shown.to_owned(), FontId::proportional(FONT), egui::Color32::WHITE).size().x);
        let area = ui.interact(Rect::from_min_max(pos2(left, field.top()), pos2(right, field.bottom())), id.with("area"), Sense::click());
        if area.clicked() && enabled {
            ui.memory_mut(|m| m.request_focus(id));
        }
        (right - w - 2.0).max(left)
    } else {
        left
    };
    let edit = egui::TextEdit::singleline(&mut *text)
        .id(id)
        .font(FontId::proportional(FONT))
        .text_color(color)
        .hint_text(RichText::new(hint).size(FONT).color(theme.faint))
        .frame(egui::Frame::NONE)
        .margin(Margin::ZERO)
        .interactive(enabled)
        .desired_width((right - left).max(10.0));
    let line = text_line(ui, field, left, right);
    // (In a child of its own: the row goes on after the whole field, not
    // after the text's narrower part.)
    let mut line_ui = ui.new_child(UiBuilder::new().max_rect(line));
    line_ui.visuals_mut().text_cursor.stroke = Stroke::NONE;
    let out = edit.show(&mut line_ui);
    draw_caret(ui, &out, text, field, theme);
    out.response.response
}

/// The text cursor of a field, drawn as the search box's: egui's runs the
/// whole height of the line (above the letters too). Blinks as the
/// search box's does.
fn draw_caret(ui: &mut Ui, out: &egui::text_edit::TextEditOutput, text: &str, field: Rect, theme: &Theme) {
    if !out.response.response.has_focus() {
        return;
    }
    let Some(range) = out.cursor_range else { return };
    let index: usize = range.primary.index.into();
    let before: String = text.chars().take(index).collect();
    let w = ui.fonts_mut(|f| f.layout_no_wrap(before, FontId::proportional(FONT), egui::Color32::WHITE).size().x);
    let x = (out.galley_pos.x + w).round();
    if crate::caret::visible(ui.ctx(), (field.min.x as i32, field.min.y as i32, text, index)) {
        let h = (FONT + 3.0).min(field.height() - 8.0);
        let c = field.center().y;
        ui.painter().with_clip_rect(field).vline(x, c - h / 2.0..=c + h / 2.0, Stroke::new(1.5_f32, theme.accent));
    }
}

/// Where a field's line of text goes: from `left` to `right`, as tall as
/// a line of the fields' font, in the middle of `field`.
fn text_line(ui: &mut Ui, field: Rect, left: f32, right: f32) -> Rect {
    let h = ui.fonts_mut(|f| f.layout_no_wrap("Ag".to_owned(), FontId::proportional(FONT), egui::Color32::WHITE).size().y);
    let top = (field.center().y - h / 2.0).round();
    Rect::from_min_max(pos2(left, top), pos2(right, top + h))
}

/// A number field `width` wide with the dropdown of its unit (`options`)
/// at its right end, `unit_w` wide. The number's response and the unit's.
#[allow(clippy::too_many_arguments)]
fn number_with_unit<T: Copy + PartialEq>(
    ui: &mut Ui,
    theme: &Theme,
    id: Id,
    text: &mut String,
    hint: &str,
    unit_id: Id,
    unit: &mut T,
    options: &[(T, &str)],
    width: f32,
    unit_w: f32,
) -> (egui::Response, egui::Response) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::hover());
    let focused = ui.memory(|m| m.has_focus(id) || m.has_focus(unit_id.with("button")));
    field_frame(ui, rect, theme, focused);
    let split = rect.right() - unit_w;
    let r = text_aligned(ui, theme, id, rect, text, rect.left() + FIELD_PAD, split - 6.0, hint, theme.text, true, true);
    let u = dropdown_at(ui, theme, unit_id, Rect::from_min_max(pos2(split, rect.top()), rect.max), unit, &as_items(options), false, None).0;
    (r, u)
}

/// A dropdown `width` wide, looking like the fields, with the columns'
/// sort triangle (see [`dropdown_at`]).
pub(crate) fn dropdown<T: Copy + PartialEq>(ui: &mut Ui, theme: &Theme, id: Id, value: &mut T, options: &[(T, &str)], width: f32) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::hover());
    dropdown_at(ui, theme, id, rect, value, &as_items(options), true, None).0
}

/// An entry of a dropdown's list (see [`dropdown_items`]).
#[derive(Clone, Copy)]
pub(crate) enum DropItem<'a, T> {
    /// An option: picked, it is the dropdown's value.
    Option(T, &'a str),
    /// A command that adds something ("New column set…"), with a + before
    /// it as the drive menu's "Add bookmark…" has: done when clicked, or with Enter
    /// or Space while the open list's cursor is on it. ↑ ↓ on the closed
    /// dropdown go past it, so they never do it.
    Command(&'a str),
    /// A line between groups of entries.
    Separator,
}

/// Options as a dropdown's entries.
fn as_items<'a, T: Copy>(options: &[(T, &'a str)]) -> Vec<DropItem<'a, T>> {
    options.iter().map(|&(v, l)| DropItem::Option(v, l)).collect()
}

/// A dropdown `width` wide whose list can also have commands and lines
/// (`items`). The command done, if one was: which (0: the first command).
pub(crate) fn dropdown_items<T: Copy + PartialEq>(
    ui: &mut Ui,
    theme: &Theme,
    id: Id,
    value: &mut T,
    items: &[DropItem<'_, T>],
    width: f32,
) -> (egui::Response, Option<usize>) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::hover());
    dropdown_at(ui, theme, id, rect, value, items, true, None)
}

/// The same with the chosen option's root icon (`icon`) inside the box
/// before its text, as a context box has an item's icon (a plugin, say),
/// `height` tall (as the fields beside it).
#[allow(clippy::too_many_arguments)]
pub(crate) fn icon_dropdown<T: Copy + PartialEq>(
    ui: &mut Ui,
    theme: &Theme,
    id: Id,
    value: &mut T,
    options: &[(T, &str)],
    icon: &dyn Fn(T) -> crate::tabs::RootIcon,
    width: f32,
    height: f32,
) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    dropdown_at(ui, theme, id, rect, value, &as_items(options), true, Some(icon)).0
}

/// A dropdown at `rect`: a click, Enter or Space opens the list of
/// `items` under it; ↑ / ↓ go to the option before or after (with the
/// list open, also to its commands). `framed`: with a field's box;
/// otherwise it is the end of a field (a unit), set off by a line. The
/// command done, if one was (0: the first command).
#[allow(clippy::too_many_arguments)]
fn dropdown_at<T: Copy + PartialEq>(
    ui: &mut Ui,
    theme: &Theme,
    id: Id,
    rect: Rect,
    value: &mut T,
    items: &[DropItem<'_, T>],
    framed: bool,
    icon: Option<&dyn Fn(T) -> crate::tabs::RootIcon>,
) -> (egui::Response, Option<usize>) {
    let r = ui.interact(rect, id.with("button"), Sense::CLICK.union(Sense::FOCUSABLE));
    let mut open = ui.ctx().data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    // With the list open, the command its cursor is on (an index into
    // `items`); on an option, it is the value instead.
    let cursor_id = id.with("cursor");
    let mut cursor = if open { ui.ctx().data(|d| d.get_temp::<usize>(cursor_id)) } else { None };
    let mut command = None;
    let focused = r.has_focus();
    if focused {
        let filter = egui::EventFilter { tab: false, horizontal_arrows: false, vertical_arrows: true, escape: false };
        ui.memory_mut(|m| m.set_focus_lock_filter(r.id, filter));
    }
    let options: Vec<(T, &str)> = items.iter().filter_map(|item| if let DropItem::Option(v, l) = *item { Some((v, l)) } else { None }).collect();
    let current = options.iter().position(|(v, _)| v == value).unwrap_or(0);
    if r.clicked() {
        // Opened with the mouse: the keyboard comes along, for ↑ ↓.
        r.request_focus();
    }
    let pressed = focused && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter) || i.consume_key(Modifiers::NONE, Key::Space));
    if pressed && open {
        command = cursor;
    }
    if r.clicked() || pressed {
        open = !open;
        cursor = None;
    }
    // Open or not: with the list open, the one chosen is lit in it.
    if focused && !options.is_empty() {
        let down = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown));
        let up = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp));
        if open && (down || up) {
            // Through the options and commands, as the list shows them.
            let at = cursor.or_else(|| items.iter().position(|item| matches!(item, DropItem::Option(v, _) if v == value))).unwrap_or(0);
            let stop = |i: &usize| !matches!(items[*i], DropItem::Separator);
            let next = if down { (at + 1..items.len()).find(stop) } else { (0..at).rev().find(stop) };
            match next.map(|i| (i, items[i])) {
                Some((_, DropItem::Option(v, _))) => {
                    *value = v;
                    cursor = None;
                }
                Some((i, DropItem::Command(_))) => cursor = Some(i),
                _ => {}
            }
        } else if down {
            *value = options[(current + 1).min(options.len() - 1)].0;
        } else if up {
            *value = options[current.saturating_sub(1)].0;
        }
    }
    let p = ui.painter();
    if framed {
        let fill = if r.hovered() { theme.hover } else { theme.panel };
        let stroke = if focused || open { Stroke::new(1.5_f32, theme.accent) } else { Stroke::new(1.0_f32, theme.border) };
        p.rect(rect, 6.0, fill, stroke, egui::StrokeKind::Inside);
    } else {
        p.vline(rect.left(), rect.top() + 6.0..=rect.bottom() - 6.0, Stroke::new(1.0_f32, theme.border));
        let inside = rect.shrink2(vec2(3.0, 3.0));
        if r.hovered() || open {
            p.rect_filled(inside, 4.0, theme.hover);
        }
        if focused {
            p.rect_stroke(inside, 4.0, Stroke::new(1.5_f32, theme.accent), egui::StrokeKind::Inside);
        }
    }
    let label = options.iter().find(|(v, _)| v == value).map_or("", |(_, l)| *l);
    // The text, ending in … if it doesn't fit (then in full on hover).
    let font = FontId::proportional(if framed { FONT } else { 13.0 });
    let color = if framed { theme.text } else { theme.muted };
    let mut pad = if framed { FIELD_PAD } else { 8.0 };
    // The chosen option's icon, then the text after it.
    if let Some(icon) = icon {
        crate::tabs::root_icon(p, pos2(rect.left() + pad + 8.0, rect.center().y), theme.file_icon, icon(*value));
        pad += 24.0;
    }
    let room = (rect.width() - pad - 20.0).max(0.0);
    let full = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), font.clone(), color).size().x);
    let mut job = egui::text::LayoutJob::single_section(label.to_owned(), egui::TextFormat::simple(font, color));
    job.wrap = egui::text::TextWrapping::truncate_at_width(room);
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    p.galley(pos2(rect.left() + pad, rect.center().y - galley.size().y / 2.0), galley, color);
    crate::panel::triangle(p, pos2(rect.right() - 11.0, rect.center().y), true, theme.muted);
    ui.ctx().accesskit_node_builder(r.id, |b| {
        b.set_role(egui::accesskit::Role::ComboBox);
        b.set_value(label);
    });
    let r = if full > room { r.on_hover_text(label) } else { r };
    if open {
        let mut picked = None;
        let (at, _) = popup_place(ui, id.with("list"), rect);
        let area = egui::Area::new(id.with("list"))
            .order(egui::Order::Foreground)
            .fixed_pos(at)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    // Every row as wide as the list: the dropdown's width,
                    // or the widest text's.
                    let font = FontId::proportional(FONT);
                    let text_x = if icon.is_some() { LIST_ICON_TEXT_X } else { LIST_TEXT_X };
                    let widest = items
                        .iter()
                        .filter_map(|item| match *item {
                            DropItem::Option(_, l) => Some((l, 0.0)),
                            DropItem::Command(l) => Some((l, COMMAND_TEXT_X - LIST_TEXT_X)),
                            DropItem::Separator => None,
                        })
                        .map(|(l, extra)| extra + ui.fonts_mut(|f| f.layout_no_wrap(l.to_owned(), font.clone(), theme.text).size().x))
                        .fold(0.0_f32, f32::max);
                    let width = (rect.width() - 12.0).max(widest + text_x + 12.0).max(60.0);
                    for (i, item) in items.iter().enumerate() {
                        match *item {
                            DropItem::Option(v, l) => {
                                if list_row(ui, theme, l, v == *value && cursor.is_none(), icon.map(|icon| icon(v)), width).clicked() {
                                    picked = Some(v);
                                }
                            }
                            DropItem::Command(l) => {
                                if command_row(ui, theme, l, cursor == Some(i), width).clicked() {
                                    command = Some(i);
                                }
                            }
                            DropItem::Separator => {
                                let (line, _) = ui.allocate_exact_size(vec2(width, 9.0), Sense::hover());
                                ui.painter().hline(line.left() + 6.0..=line.right() - 6.0, line.center().y, Stroke::new(1.0_f32, theme.border));
                            }
                        }
                    }
                });
            });
        remember_popup(ui, id.with("list"), area.response.rect);
        if let Some(v) = picked {
            *value = v;
            open = false;
        } else if command.is_some() {
            open = false;
        } else if ui.input(|i| i.pointer.any_click()) && !area.response.contains_pointer() && !r.clicked() {
            open = false;
        }
    }
    ui.ctx().data_mut(|d| {
        d.insert_temp(id, open);
        match cursor.filter(|_| open) {
            Some(i) => {
                d.insert_temp(cursor_id, i);
            }
            None => d.remove::<usize>(cursor_id),
        }
    });
    // Which command: counted among the commands only.
    let command = command.map(|i| items[..i].iter().filter(|item| matches!(item, DropItem::Command(_))).count());
    (r, command)
}

/// Where the popup list `id` of a field at `anchor` opens: under it, or
/// over it when there isn't room under it in the window (the dialog's is
/// only as tall as its contents) and there is more over it. With the room
/// it has there. (How tall it is: as last shown, see [`remember_popup`].)
fn popup_place(ui: &Ui, id: Id, anchor: Rect) -> (Pos2, f32) {
    let screen = ui.ctx().viewport_rect();
    let want = ui.ctx().data(|d| d.get_temp::<f32>(id.with("height"))).unwrap_or(0.0);
    let below = screen.bottom() - anchor.bottom() - 6.0;
    let above = anchor.top() - screen.top() - 6.0;
    if want <= below || below >= above {
        (anchor.left_bottom() + vec2(0.0, 2.0), below)
    } else {
        (pos2(anchor.left(), anchor.top() - 2.0 - want.min(above)), above)
    }
}

/// How tall the popup list `id` was shown (`rect`), for [`popup_place`].
fn remember_popup(ui: &Ui, id: Id, rect: Rect) {
    let key = id.with("height");
    let old = ui.ctx().data(|d| d.get_temp::<f32>(key)).unwrap_or(0.0);
    if (old - rect.height()).abs() > 0.5 {
        ui.ctx().data_mut(|d| d.insert_temp(key, rect.height()));
        ui.ctx().request_repaint();
    }
}

/// A checkbox with `label` after it: a click, or Space with the keyboard
/// on it, checks or unchecks it (and Alt with `key`, which shows over the
/// box while Alt is held). `hint`: what it means, on hover.
#[allow(clippy::too_many_arguments)]
pub(crate) fn checkbox(ui: &mut Ui, theme: &Theme, id: Id, value: &mut bool, label: &str, key: Option<char>, enabled: bool, hint: Option<&str>) -> egui::Response {
    let color = if enabled { theme.text } else { theme.disabled };
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), FontId::proportional(13.5), color));
    let (rect, _) = ui.allocate_exact_size(vec2(15.0 + 8.0 + galley.size().x, 24.0), Sense::hover());
    let sense = if enabled { Sense::CLICK.union(Sense::FOCUSABLE) } else { Sense::hover() };
    let r = ui.interact(rect, id, sense);
    if r.clicked() {
        *value = !*value;
    }
    let p = ui.painter();
    let b = Rect::from_min_size(pos2(rect.left(), rect.center().y - 7.5), vec2(15.0, 15.0));
    let on = *value;
    let (fill, border) = match (on && enabled, r.hovered() && enabled) {
        (true, _) => (theme.strong_fill(theme.accent), theme.strong_fill(theme.accent)),
        (false, true) => (theme.panel, theme.accent),
        (false, false) => (theme.panel, theme.border),
    };
    p.rect(b, 3.0, fill, Stroke::new(1.0_f32, border), egui::StrokeKind::Inside);
    if on {
        let mark = if !enabled { theme.disabled } else { theme.on_strong() };
        let stroke = Stroke::new(1.8_f32, mark);
        p.line_segment([b.left_center() + vec2(3.0, 0.0), b.center_bottom() + vec2(-1.0, -3.5)], stroke);
        p.line_segment([b.center_bottom() + vec2(-1.0, -3.5), b.right_top() + vec2(-3.0, 3.5)], stroke);
    }
    if r.has_focus() {
        p.rect_stroke(b.expand(2.5), 4.0, Stroke::new(1.5_f32, theme.accent), egui::StrokeKind::Outside);
    }
    p.galley(pos2(b.right() + 8.0, rect.center().y - galley.size().y / 2.0), galley, color);
    if let Some(k) = key.filter(|_| enabled) {
        dialog::key_badge(ui, theme, b.left() - 1.0, b.center().y, k, Some(id));
    }
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, on, label));
    match hint {
        Some(h) if enabled => r.on_hover_text(h),
        Some(h) => r.on_disabled_hover_text(h),
        None => r,
    }
}

/// A toggle inside a field (Aa, ab, .*) at `rect`: a click, or Space
/// with the keyboard on it, turns it on or off. `hint`: what it is.
#[allow(clippy::too_many_arguments)]
fn toggle(ui: &mut Ui, theme: &Theme, id: Id, rect: Rect, value: &mut bool, label: &str, hint: &str, enabled: bool) -> egui::Response {
    let sense = if enabled { Sense::CLICK.union(Sense::FOCUSABLE) } else { Sense::hover() };
    let r = ui.interact(rect, id, sense);
    if r.clicked() {
        *value = !*value;
    }
    paint_toggle(ui, theme, rect, *value && enabled, r.hovered() && enabled, r.has_focus(), enabled, label);
    // Its key (in its tooltip: `Match case (Alt+C)`) over its top right
    // corner while Alt is held.
    if let Some(k) = hint.strip_suffix(')').and_then(|h| h.rsplit_once("(Alt+")).and_then(|(_, k)| k.chars().next()).filter(|_| enabled) {
        dialog::key_badge(ui, theme, rect.right() - 8.0, rect.top(), k.to_ascii_lowercase(), Some(id));
    }
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, *value, hint));
    if enabled { dialog::on_hover_keys(r, theme, hint) } else { r.on_disabled_hover_text(hint) }
}

/// Draws a toggle inside a field (Aa, ab, .*) at `rect`, on or off, as
/// Find files' Containing and the viewer's search have them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_toggle(ui: &Ui, theme: &Theme, rect: Rect, on: bool, hovered: bool, focused: bool, enabled: bool, label: &str) {
    let p = ui.painter();
    if on && theme.high_contrast.is_some() {
        theme.fill(p, rect, 4.0, theme.selection);
    } else if on {
        p.rect(rect, 4.0, theme.selection, Stroke::new(1.0_f32, theme.accent), egui::StrokeKind::Inside);
    } else if hovered {
        p.rect_filled(rect, 4.0, theme.hover);
    }
    if focused {
        p.rect_stroke(rect.expand(1.5), 5.0, Stroke::new(1.5_f32, theme.accent), egui::StrokeKind::Outside);
    }
    let color = if !enabled { theme.disabled } else if on { theme.text } else { theme.muted };
    // Centered on its letters' box, as the fields' text is (see `text_line`).
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), FontId::proportional(13.0), color));
    p.galley((rect.center() - galley.size() / 2.0).round(), galley, color);
}

/// A line that opens (or closes) what is under it: a triangle, `label`,
/// and `summary` (what is set there). A click, or Enter or Space with the
/// keyboard on it (or Alt and `key`), opens or closes it.
fn disclosure(ui: &mut Ui, theme: &Theme, id: Id, open: bool, label: &str, key: char, summary: &str) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let r = ui.interact(rect, id, Sense::CLICK.union(Sense::FOCUSABLE));
    let p = ui.painter();
    if r.hovered() {
        p.rect_filled(rect, 5.0, theme.hover);
    }
    if r.has_focus() {
        p.rect_stroke(rect, 5.0, Stroke::new(1.5_f32, theme.accent), egui::StrokeKind::Inside);
    }
    // The triangle: down when open, pointing right when closed.
    let c = pos2(rect.left() + 10.0, rect.center().y);
    if open {
        crate::panel::triangle(p, c, true, theme.muted);
    } else {
        let pts = vec![c + vec2(-2.5, -4.5), c + vec2(3.0, 0.0), c + vec2(-2.5, 4.5)];
        p.add(egui::Shape::convex_polygon(pts, theme.muted, Stroke::NONE));
    }
    let shown = p.text(pos2(rect.left() + 22.0, rect.center().y), Align2::LEFT_CENTER, label, FontId::proportional(13.5), theme.text);
    dialog::key_badge(ui, theme, rect.left() + 2.0, rect.center().y, key, Some(id));
    let room = rect.right() - shown.right() - 18.0;
    let mut job = egui::text::LayoutJob::single_section(summary.to_owned(), egui::TextFormat::simple(FontId::proportional(13.0), theme.muted));
    job.wrap = egui::text::TextWrapping::truncate_at_width(room.max(0.0));
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    p.galley(pos2(shown.right() + 10.0, rect.center().y - galley.size().y / 2.0), galley, theme.muted);
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{label}: {summary}")));
    r
}

/// A plain button like the footer's (Cancel), for beside it.
pub(crate) fn plain_button(ui: &mut Ui, theme: &Theme, label: &str) -> egui::Response {
    let state = dialog::pointer_state(ui, ui.next_auto_id());
    let button = egui::Button::new(RichText::new(label).color(theme.text))
        .fill(dialog::plain_fill(theme, state))
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(6)
        .min_size(dialog::BUTTON);
    let r = ui.add(button);
    dialog::focus_ring(ui, &r, theme);
    r
}
