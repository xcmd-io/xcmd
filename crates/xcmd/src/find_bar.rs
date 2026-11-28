//! Find files (Alt+F7): a bar in the tab, between its path and its list,
//! and the search it runs.
//!
//! Alt+F7 puts the tab in *search mode*: the bar opens expanded, with the
//! fields, and the list is empty. Starting a search collapses the bar to a
//! line saying what was searched for (and whether the search is running,
//! done or stopped), and the items found go into the tab's own list, each
//! named with its folder relative to the folder searched (`src\app.rs`),
//! so everything that works on a folder's items works on them (see
//! `app.rs`, which sends an operation once for each folder its items are
//! in). Alt+F7 (or a click on the line) expands the bar again; the items
//! stay until another search starts. Esc collapses an expanded bar (before
//! anything was searched, it leaves search mode); in the list, Esc stops a
//! search that runs, and then leaves search mode, back to the folder.
//!
//! Names are read as quick search and the filter read them (see
//! `xcmd_core::search::Query`), names to leave out included. Hidden items
//! are found if the panels show them.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eframe::egui::{
    self, pos2, text::{CCursor, CCursorRange}, vec2, Align2, CursorIcon, FontId, Id, Key, Margin, Modifiers, Rect, RichText,
    Sense, Stroke, Ui, UiBuilder,
};
use xcmd_core::find::{self, Archives, Content, Criteria, Finder, Root, Slots, Stats, TimeUnit, What};
use xcmd_core::host::{PluginHost, Waker};
use xcmd_core::path;
use xcmd_core::search::{NameFilter, Query};
use xcmd_protocol::Entry;

use crate::dialog;
use crate::fmt;
use crate::panel::FIELD_FONT;
use crate::theme::Theme;

/// Names searched for before, newest first, offered under the Names field.
pub const HISTORY: usize = 20;
/// Width of the labels on the left of the fields.
const LABEL_W: f32 = 84.0;
/// Height of a row of fields.
const ROW_H: f32 = 22.0; // a field and a little room
/// Height of the collapsed bar.
const COLLAPSED_H: f32 = 26.0;

/// What the bar asks the app to do.
pub enum BarAction {
    /// Search the folder. `names`: the Names field as typed (for the
    /// history and the tab's name); `description`: what is searched for,
    /// in words (for the collapsed bar).
    /// `selected`: search only the items selected in the tab (Selected
    /// items); `criteria.archives`: search in archives too.
    Find { criteria: Criteria, names: String, description: String, selected: bool },
    Stop,
    /// Shift+Del in the list of names searched before: take this one out
    /// of it (the app keeps the list in the settings).
    Forget(String),
    /// Leave search mode: back to the folder (Close, or Esc before anything
    /// was searched).
    Leave,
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

/// The bar of a tab in search mode.
pub struct FindBar {
    uid: u64,
    /// The folder searched (the tab's folder when search mode began).
    pub root: String,
    /// The fields are shown; collapsed, what was searched for.
    pub expanded: bool,
    pub names: String,
    history: Vec<String>,
    /// Up / Down in the Names field: which of `history` it shows (None:
    /// what was typed, kept in `typed`).
    history_pos: Option<usize>,
    typed: String,
    /// The list of names searched before is open under the field.
    history_open: bool,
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
    /// More: Size and Modified are shown.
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
    min_size: String,
    max_size: String,
    when: When,
    when_n: String,
    when_unit: TimeUnit,
    links: bool,
    /// Why the search can't start (a field that isn't valid).
    error: Option<String>,
    /// Give the keyboard to the Names field next frame.
    focus_names: bool,
    /// Let go of the keyboard next frame (to the list).
    release_focus: bool,
    /// A field or button of the bar has the keyboard: its keys are its own.
    pub has_focus: bool,
    /// Height of the contents last drawn.
    height: f32,
}

impl FindBar {
    /// Search mode for tab `uid`, showing folder `root`: expanded, with
    /// `names` in the Names field (the last ones searched for).
    /// `archives_ok`: its plugin's archives can be searched.
    pub fn new(uid: u64, root: String, names: String, history: Vec<String>, archives_ok: bool) -> Self {
        FindBar {
            uid,
            root,
            expanded: true,
            names,
            history,
            history_pos: None,
            typed: String::new(),
            history_open: false,
            caret_to_end: true,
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
            when: When::Any,
            when_n: String::new(),
            when_unit: TimeUnit::Days,
            links: false,
            error: None,
            focus_names: true,
            release_focus: false,
            has_focus: false,
            height: 260.0,
        }
    }

    /// Alt+F7 in search mode: the fields again, with the keyboard.
    pub fn expand(&mut self) {
        self.expanded = true;
        self.focus_names = true;
        self.caret_to_end = true;
    }

    /// The fields go; what was searched for stays. The keyboard goes to the list.
    pub fn collapse(&mut self) {
        self.expanded = false;
        self.history_open = false;
        self.release_focus = true;
    }

    /// The names searched for before (the app keeps them in the settings).
    pub fn set_history(&mut self, history: Vec<String>) {
        // (Unchanged, as in the bar it was changed in: where it was stays.)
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

    /// How tall the bar is (as last drawn).
    pub fn height(&self) -> f32 {
        if self.expanded { self.height } else { COLLAPSED_H }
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

    /// The Containing options' dropdown text: what its checkboxes say.
    fn content_options_text(&self) -> String {
        let mut text = if self.match_case { "Match case" } else { "Any case" }.to_owned();
        if self.whole_words {
            text.push_str(", whole words");
        }
        if self.content_regex {
            text.push_str(", regex");
        }
        if self.not_containing {
            text.push_str(", not containing");
        }
        text
    }

    /// Only the selected items are searched.
    fn searches_selection(&self) -> bool {
        self.selected_only && self.selected > 0
    }

    /// The Find dropdown's text: what its checkboxes say.
    fn find_text(&self) -> String {
        let mut text = match (self.files, self.folders) {
            (true, false) => "Files",
            (false, true) => "Folders",
            _ => "Files and folders",
        }
        .to_owned();
        if self.archives && self.archives_ok {
            text.push_str(", in archives");
        }
        if self.links {
            text.push_str(", in links");
        }
        if self.searches_selection() {
            text.push_str(", in selection");
        }
        text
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
        let min_size = find::parse_size(&self.min_size).map_err(|e| format!("Size: {e}"))?;
        let max_size = find::parse_size(&self.max_size).map_err(|e| format!("Size: {e}"))?;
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
        let mut parts = vec![if names.is_empty() { "All names".to_owned() } else { format!("“{names}”") }];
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

    /// Draws the bar in `rect` (as wide as the panel; see
    /// [`FindBar::height`]). `results`: the search shown in the tab, if any.
    /// `selected`: how many items are selected in the tab.
    pub fn ui(&mut self, ui: &mut Ui, rect: Rect, theme: &Theme, results: Option<&FindResults>, selected: usize) -> Option<BarAction> {
        self.selected = selected;
        let painter = ui.painter_at(rect);
        painter.hline(rect.left() + 1.0..=rect.right() - 1.0, rect.bottom(), Stroke::new(1.0_f32, theme.border));
        if std::mem::take(&mut self.release_focus) {
            let names_id = self.id("names");
            ui.memory_mut(|m| m.surrender_focus(names_id));
            self.has_focus = false;
        }
        if !self.expanded {
            self.collapsed_ui(ui, rect, theme, results);
            return None;
        }
        let mut action = None;
        let mut focus = false;
        let mut submit = false;
        let running = results.is_some_and(FindResults::is_running);
        let names_id = self.id("names");
        let names_focused = ui.memory(|m| m.has_focus(names_id));
        // Keys taken before the fields see them. Esc: closes the list of
        // names searched before, or collapses the bar (before anything was
        // searched: leaves search mode). Up / Down: the names searched before.
        let menus = ["what", "when", "when-unit", "content-options"].map(|k| self.id(k));
        let menu_open = menus.iter().any(|&m| ui.ctx().data(|d| d.get_temp::<bool>(m)).unwrap_or(false));
        if self.has_focus && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            if menu_open {
                ui.ctx().data_mut(|d| {
                    for &m in &menus {
                        d.insert_temp(m, false);
                    }
                });
            } else if self.history_open {
                self.history_open = false;
            } else if results.is_some() {
                self.collapse();
            } else {
                action = Some(BarAction::Leave);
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
                    action = Some(BarAction::Forget(name));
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
        let enter = |r: &egui::Response| r.lost_focus() && r.ctx.input(|i| i.key_pressed(Key::Enter));
        let inner = Rect::from_min_max(pos2(rect.left() + 14.0, rect.top() + 6.0), pos2(rect.right() - 14.0, rect.top() + 2000.0));
        // The labels on the left: at most half the bar.
        let label_w = LABEL_W.min(inner.width() * 0.5);
        let used = ui
            .scope_builder(UiBuilder::new().max_rect(inner), |ui| {
                ui.set_clip_rect(rect.intersect(ui.clip_rect()));
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                // Fields, menus and buttons as the search box.
                fieldlike(ui, theme);

                // Names, with the names searched before under its ▾.
                ui.horizontal(|ui| {
                    row_label(ui, theme, label_w, "Names");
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
                });

                // Containing, and its options (as wide as Levels below);
                // when there isn't room for both, the options go to a row
                // of their own, as Levels below does.
                let options_w = levels_width(ui, theme) - 16.0;
                let mut options_own_row = false;
                ui.horizontal(|ui| {
                    row_label(ui, theme, label_w, "Containing");
                    let spacing = ui.spacing().item_spacing.x;
                    let room = ui.available_width();
                    options_own_row = room < 140.0 + options_w + spacing;
                    let field_w = if options_own_row { room } else { room - options_w - spacing };
                    let invalid = self.content_spec().is_some_and(|c| c.patterns().is_err());
                    let can_read = self.archives_ok;
                    let id = self.id("content");
                    let hint = if can_read { "text in the files" } else { "files can't be read here" };
                    let r = ui
                        .add_enabled_ui(can_read, |ui| status_field(ui, theme, id, &mut self.content, field_w.max(40.0), hint, invalid.then_some("Not a valid pattern yet")))
                        .inner;
                    if r.changed() {
                        self.error = None;
                    }
                    focus |= r.has_focus();
                    submit |= enter(&r);
                    if !options_own_row {
                        let width = ui.available_width().max(80.0);
                        focus |= self.content_options_ui(ui, theme, width);
                    }
                });
                if options_own_row {
                    ui.horizontal(|ui| {
                        row_label(ui, theme, label_w, "");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let width = options_w.min(ui.available_width()).max(80.0);
                            focus |= self.content_options_ui(ui, theme, width);
                        });
                    });
                }

                let mut levels_own_row = false;
                ui.horizontal(|ui| {
                    row_label(ui, theme, label_w, "Find");
                    let (id, shown) = (self.id("what"), self.find_text());
                    let archives = if self.archives_ok { "In archives" } else { "In archives (not here)" };
                    let (files, folders, any_selected) = (self.files, self.folders, self.selected > 0);
                    let mut items = vec![
                        Check { label: "Files", value: &mut self.files, enabled: true, hint: None },
                        Check { label: "Folders", value: &mut self.folders, enabled: true, hint: None },
                        Check { label: archives, value: &mut self.archives, enabled: self.archives_ok, hint: Some("ZIP files found are searched too, as folders") },
                        Check { label: "In links", value: &mut self.links, enabled: true, hint: Some("Folders that are symbolic links (or junctions) are searched too") },
                    ];
                    // Only while something is selected.
                    if any_selected {
                        items.push(Check { label: "In selection", value: &mut self.selected_only, enabled: true, hint: Some("Only the selected items are searched") });
                    }
                    // As wide as the row allows, before Levels below and its
                    // field, which end where the Names field does; when
                    // there isn't room for both, Levels below goes to a row
                    // of its own.
                    let levels = levels_width(ui, theme);
                    let room = ui.available_width();
                    levels_own_row = room < 140.0 + levels;
                    let width = if levels_own_row { room } else { room - levels };
                    focus |= check_dropdown(ui, theme, id, &mut items, &shown, width).has_focus();
                    // Files or folders: one of them at least.
                    if !self.files && !self.folders {
                        (self.files, self.folders) = (files, folders);
                    }
                    if !levels_own_row {
                        let (f, e) = self.levels_ui(ui, theme);
                        focus |= f;
                        submit |= e;
                    }
                });
                if levels_own_row {
                    ui.horizontal(|ui| {
                        row_label(ui, theme, label_w, "");
                        let (f, e) = self.levels_ui(ui, theme);
                        focus |= f;
                        submit |= e;
                    });
                }
                // More: Size and Modified; always while one of them is set,
                // so no limit in effect is ever out of sight.
                let more_set = !self.min_size.trim().is_empty() || !self.max_size.trim().is_empty() || self.when != When::Any;
                if more_set {
                    self.more = true;
                }
                if self.more {
                    // Size: "at most" goes under "at least" when the row is
                    // too narrow for both (the fields then line up), and
                    // narrower still, each field goes under its words.
                    let spacing = ui.spacing().item_spacing.x;
                    // (From the bar's own width: what is left of a row can be more
                    // once something before has run past the edge.)
                    let room = inner.width() - label_w - spacing;
                    let (least, most) = (text_width(ui, theme, "at least"), text_width(ui, theme, "at most"));
                    let size_split = room < least + most + 2.0 * (SIZE_FIELD_W + spacing) + 8.0 + spacing;
                    let size_stacked = room < least.max(most) + spacing + SIZE_FIELD_W;
                    let words_w = if size_split { least.max(most) } else { 0.0 };
                    let rows: &[&[(bool, bool)]] = if size_stacked {
                        // (at most?, the field?)
                        &[&[(false, false)], &[(false, true)], &[(true, false)], &[(true, true)]]
                    } else if size_split {
                        &[&[(false, false), (false, true)], &[(true, false), (true, true)]]
                    } else {
                        &[&[(false, false), (false, true), (true, false), (true, true)]]
                    };
                    for (n, row) in rows.iter().enumerate() {
                        ui.horizontal(|ui| {
                            row_label(ui, theme, label_w, if n == 0 { "Size" } else { "" });
                            for &(most, is_field) in row.iter() {
                                if is_field {
                                    let (f, e) = self.size_field(ui, theme, most);
                                    focus |= f;
                                    submit |= e;
                                } else {
                                    if most && !size_split {
                                        ui.add_space(8.0);
                                    }
                                    size_words(ui, theme, most, words_w);
                                }
                            }
                        });
                    }
                    // Modified: how many of what goes under "Within the
                    // last" / "More than" when the row is too narrow, and
                    // narrower still, of what goes under how many.
                    let ago = if self.when == When::Before { spacing + text_width(ui, theme, "ago") } else { 0.0 };
                    let unit_w = WHEN_UNIT_W + ago;
                    let amount_w = WHEN_N_W + spacing + unit_w;
                    let any = self.when == When::Any;
                    let when_split = !any && room < WHEN_W + spacing + amount_w;
                    let when_stacked = !any && room < amount_w;
                    // Each row: the dropdown, how many, of what.
                    let rows: &[[bool; 3]] = if any {
                        &[[true, false, false]]
                    } else if when_stacked {
                        &[[true, false, false], [false, true, false], [false, false, true]]
                    } else if when_split {
                        &[[true, false, false], [false, true, true]]
                    } else {
                        &[[true, true, true]]
                    };
                    for (n, &[when, how_many, of_what]) in rows.iter().enumerate() {
                        ui.horizontal(|ui| {
                            row_label(ui, theme, label_w, if n == 0 { "Modified" } else { "" });
                            if when {
                                let label = |w: When| match w {
                                    When::Any => "Any time",
                                    When::Within => "Within the last",
                                    When::Before => "More than",
                                };
                                let options = [When::Any, When::Within, When::Before].map(|w| (w, label(w)));
                                let width = WHEN_W.min(room).max(MIN_DROPDOWN_W);
                                focus |= dropdown(ui, theme, self.id("when"), &mut self.when, &options, width).has_focus();
                            }
                            if how_many {
                                let r = field(ui, theme, self.id("when-n"), &mut self.when_n, WHEN_N_W.min(room).max(24.0), "7");
                                focus |= r.has_focus();
                                submit |= enter(&r);
                            }
                            if of_what {
                                let options = TimeUnit::ALL.map(|u| (u, u.label()));
                                let width = WHEN_UNIT_W.min(room - ago).max(MIN_DROPDOWN_W);
                                focus |= dropdown(ui, theme, self.id("when-unit"), &mut self.when_unit, &options, width).has_focus();
                                if self.when == When::Before {
                                    text(ui, theme, "ago");
                                }
                            }
                        });
                    }
                }

                // More / Less, why the search can't start, and the buttons:
                // on a row of their own when there isn't room for them all.
                ui.add_space(4.0);
                let spacing = ui.spacing().item_spacing.x;
                let count = if running { 3.0 } else { 2.0 };
                let buttons_w = count * BUTTON_W + (count - 1.0) * spacing;
                let own_row = ui.available_width() < BUTTON_W + 8.0 + buttons_w + spacing;
                let mut pressed = Pressed::default();
                ui.horizontal(|ui| {
                    let hint = match (self.more, more_set) {
                        (false, _) => "Show Size and Modified",
                        (true, false) => "Hide Size and Modified",
                        (true, true) => "Clear Size and Modified to hide them",
                    };
                    let b = ui
                        .add_enabled_ui(!more_set, |ui| more_button(ui, theme, self.more))
                        .inner
                        .on_disabled_hover_text(hint)
                        .on_hover_text(hint);
                    focus |= b.has_focus();
                    if b.clicked() {
                        self.more = !self.more;
                    }
                    ui.add_space(8.0);
                    let error = self.error.clone();
                    if own_row {
                        if let Some(e) = error {
                            ui.add(small(e, theme.error));
                        }
                    } else {
                        // The error between More and the buttons, cut short if need be.
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            pressed = action_buttons(ui, theme, running);
                            if let Some(e) = error {
                                ui.add(small(e, theme.error));
                            }
                        });
                    }
                });
                if own_row {
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            pressed = action_buttons(ui, theme, running);
                        });
                    });
                }
                focus |= pressed.focus;
                submit |= pressed.find;
                if pressed.stop {
                    action = Some(BarAction::Stop);
                }
                if pressed.close {
                    action = Some(BarAction::Leave);
                }
            })
            .response
            .rect;
        let height = used.bottom() - rect.top() + 6.0;
        if (height - self.height).abs() > 0.5 {
            self.height = height;
            ui.ctx().request_repaint();
        }
        self.has_focus = focus;
        // (Names that aren't valid: the field says so; Enter does nothing.)
        let content_invalid = self.content_spec().is_some_and(|c| c.patterns().is_err());
        if submit && action.is_none() && NameFilter::error(&self.names).is_none() && !content_invalid {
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
                    self.collapse();
                    action = Some(BarAction::Find { criteria, names, description, selected });
                }
                Err(e) => self.error = Some(e),
            }
        }
        action
    }

    /// The collapsed bar: what was searched for, and whether the search
    /// runs, is done or was stopped. A click expands it.
    fn collapsed_ui(&mut self, ui: &mut Ui, rect: Rect, theme: &Theme, results: Option<&FindResults>) {
        let line = Rect::from_min_max(pos2(rect.left() + 1.0, rect.top()), pos2(rect.right() - 1.0, rect.bottom() - 1.0));
        let r = ui.interact(line, self.id("collapsed"), Sense::click());
        if r.hovered() {
            ui.painter().rect_filled(line, 0.0, theme.hover);
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if r.clicked() {
            self.expand();
        }
        let r = r.on_hover_text("Change the search (Alt+F7)");
        let (what, status) = match results {
            Some(res) => (res.description.clone(), res.status_text()),
            None => ("Nothing searched for yet".to_owned(), String::new()),
        };
        ui.ctx().accesskit_node_builder(r.id, |b| b.set_label(format!("{what} {status}. Change the search (Alt+F7)")));
        let y = line.center().y;
        let font = FontId::proportional(12.5);
        let p = ui.painter().with_clip_rect(line.shrink2(vec2(10.0, 0.0)));
        let shown = p.text(pos2(rect.left() + 12.0, y), Align2::LEFT_CENTER, what, font.clone(), theme.text);
        let mut x = shown.right() + 12.0;
        if !status.is_empty() {
            x = p.text(pos2(x, y), Align2::LEFT_CENTER, status, font.clone(), theme.muted).right() + 12.0;
        }
        // The folders that couldn't be read: their count, listed on hover.
        if let Some(res) = results.filter(|r| r.stats.unreadable > 0) {
            let label = fmt::plural(res.stats.unreadable, "item couldn't be read", "items couldn't be read");
            let rect = p.text(pos2(x, y), Align2::LEFT_CENTER, label, font, theme.error);
            let list = res.finder.unreadable();
            ui.interact(rect, self.id("unreadable"), Sense::hover()).on_hover_ui(|ui| {
                for u in list.iter().take(30) {
                    ui.label(format!("{}: {}", u.path, u.message));
                }
                if list.len() > 30 {
                    ui.label(format!("and {} more", list.len() - 30));
                }
            });
        }
    }

    /// Levels below and its field, at the right end of the row. Whether it
    /// has the keyboard, and whether Enter was pressed in it.
    fn levels_ui(&mut self, ui: &mut Ui, theme: &Theme) -> (bool, bool) {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let r = field(ui, theme, self.id("depth"), &mut self.depth, LEVELS_FIELD_W, "all");
            ui.add_space(LEVELS_GAP - ui.spacing().item_spacing.x);
            text(ui, theme, "Levels below");
            (r.has_focus(), r.lost_focus() && r.ctx.input(|i| i.key_pressed(Key::Enter)))
        })
        .inner
    }

    /// The field for "at least" (or, `most`, "at most"). Returns whether
    /// it has the keyboard, and Enter in it.
    fn size_field(&mut self, ui: &mut Ui, theme: &Theme, most: bool) -> (bool, bool) {
        let (id, hint) = if most { ("max", "2 GB") } else { ("min", "10 KB") };
        let width = SIZE_FIELD_W.min(ui.available_width()).max(40.0);
        let id = self.id(id);
        let value = if most { &mut self.max_size } else { &mut self.min_size };
        let r = field(ui, theme, id, value, width, hint);
        (r.has_focus(), r.lost_focus() && r.ctx.input(|i| i.key_pressed(Key::Enter)))
    }

    /// Containing's options: a dropdown of checkboxes, `width` wide.
    /// Returns whether it has the keyboard.
    fn content_options_ui(&mut self, ui: &mut Ui, theme: &Theme, width: f32) -> bool {
        let can_read = self.archives_ok;
        let (id, shown) = (self.id("content-options"), self.content_options_text());
        let mut items = vec![
            Check { label: "Match case", value: &mut self.match_case, enabled: can_read, hint: None },
            Check { label: "Whole words", value: &mut self.whole_words, enabled: can_read, hint: None },
            Check { label: "Regex", value: &mut self.content_regex, enabled: can_read, hint: Some("A regular expression, as in the viewer's search") },
            Check { label: "Not containing", value: &mut self.not_containing, enabled: can_read, hint: Some("Files the text is not in") },
        ];
        check_dropdown(ui, theme, id, &mut items, &shown, width).has_focus()
    }

    /// The Names field, `width` wide, with a ▾ at its right end that opens
    /// the names searched before under it. Returns the field's response
    /// and the name picked from the list, if one was.
    fn names_ui(&mut self, ui: &mut Ui, theme: &Theme, id: Id, width: f32) -> (egui::Response, Option<String>) {
        let (field_rect, _) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::hover());
        let focused = ui.memory(|m| m.has_focus(id)) || self.history_open;
        field_frame(ui, field_rect, theme, focused);
        // The ▾ at the right end.
        let chevron_rect = Rect::from_min_max(pos2(field_rect.right() - 20.0, field_rect.top()), field_rect.max);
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
            .font(FontId::proportional(FIELD_FONT))
            .text_color(if invalid { theme.error } else { theme.text })
            .hint_text(RichText::new("names, e.g. *.rs | target/").size(FIELD_FONT).color(theme.faint))
            .frame(egui::Frame::NONE)
            .margin(Margin::ZERO)
            // Up / Down are the history's, not for moving the focus.
            .event_filter(egui::EventFilter { tab: false, horizontal_arrows: true, vertical_arrows: true, escape: true })
            .desired_width(text_rect.width());
        let out = ui
            .scope_builder(UiBuilder::new().max_rect(text_rect), |ui| {
                // The search box's caret instead of egui's (see `draw_caret`).
                ui.visuals_mut().text_cursor.stroke = Stroke::NONE;
                edit.show(ui)
            })
            .inner;
        draw_caret(ui, &out, &self.names, field_rect, theme);
        if std::mem::take(&mut self.caret_to_end) {
            let mut state = out.state;
            let end = CCursor::new(self.names.chars().count());
            state.cursor.set_char_range(Some(CCursorRange::one(end)));
            state.store(ui.ctx(), out.response.response.id);
        }
        let field = out.response.response;
        if chevron.clicked() {
            self.history_open = !self.history_open;
            self.focus_names = true; // so ↑ ↓ go through the list
        }
        // The list, under the field and as wide as it.
        let mut picked = None;
        if self.history_open {
            let area = egui::Area::new(self.id("history"))
                .order(egui::Order::Foreground)
                .fixed_pos(field_rect.left_bottom() + vec2(0.0, 2.0))
                .show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_width(field_rect.width() - 12.0);
                        for (i, h) in self.history.iter().enumerate() {
                            let current = self.history_pos == Some(i) || *h == self.names;
                            if ui.selectable_label(current, RichText::new(h).color(theme.text)).clicked() {
                                picked = Some(h.clone());
                            }
                        }
                    });
                });
            let outside = ui.input(|i| i.pointer.any_click()) && !area.response.contains_pointer() && !chevron.clicked();
            if picked.is_some() || outside {
                self.history_open = false;
            }
        }
        (field, picked)
    }
}

/// The label on the left of a row of fields.
/// `width` wide; a longer label ends in … (and is shown in full on hover).
fn row_label(ui: &mut Ui, theme: &Theme, width: f32, text: &str) {
    let (rect, r) = ui.allocate_exact_size(vec2(width, ROW_H), Sense::hover());
    let font = FontId::proportional(12.5);
    let room = (width - 6.0).max(0.0);
    let full = ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font.clone(), theme.muted).size().x);
    let mut job = egui::text::LayoutJob::single_section(text.to_owned(), egui::TextFormat::simple(font, theme.muted));
    job.wrap = egui::text::TextWrapping::truncate_at_width(room);
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    ui.painter().galley(pos2(rect.left(), rect.center().y - galley.size().y / 2.0), galley, theme.muted);
    if full > room {
        r.on_hover_text(text);
    }
}

/// Text between the fields of a row.
fn text(ui: &mut Ui, theme: &Theme, s: &str) {
    ui.label(RichText::new(s).size(12.5).color(theme.text));
}

/// A small line of text that is cut off with … when too long.
fn small(text: String, color: egui::Color32) -> egui::Label {
    egui::Label::new(RichText::new(text).size(11.5).color(color)).truncate()
}

/// A search whose items the tab shows.
pub struct FindResults {
    /// The folder searched, as the plugin normalized it (the tab's folder).
    pub root: String,
    /// The Names field, as typed (for the tab's name).
    pub names: String,
    /// What was searched for, in words (for the collapsed bar).
    pub description: String,
    pub criteria: Criteria,
    /// Only these items of the folder were searched (Selected items only).
    pub selection: Option<Vec<Entry>>,
    finder: Finder,
    pub stats: Stats,
    sep: String,
    /// For each of the finder's roots: its name in the folder searched
    /// (`""`: the folder itself), which the names of what it finds start with.
    prefixes: Vec<String>,
    /// Selected items that are themselves found: shown first.
    seed: Vec<Entry>,
    /// The items found in archives (by their name in the list), and the
    /// archive each is in (its name in the list).
    archived: std::collections::HashMap<String, String>,
    /// Its end was reported by `poll`.
    ended: bool,
}

impl FindResults {
    /// Starts searching folder `root` of `host`; with `selection`, only
    /// those items of it: each is found if it matches, and the folders (and
    /// archives) among them are searched. `archives` opens the archives
    /// found (with `criteria.archives`).
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        host: Arc<PluginHost>,
        root: String,
        criteria: Criteria,
        names: String,
        description: String,
        selection: Option<Vec<Entry>>,
        archives: Option<Archives>,
        waker: Waker,
    ) -> Self {
        let sep = host.info.sep.clone();
        let archives = archives.filter(|_| criteria.archives);
        let (mut roots, mut prefixes, mut seed) = (Vec::new(), Vec::new(), Vec::new());
        let mut search = criteria.clone();
        match &selection {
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
                            roots.push(Root { path: path::join(&root, &e.name, &sep), archive: false, file: Some(e.clone()) });
                            prefixes.push(String::new());
                        } else {
                            seed.push(e.clone());
                        }
                    }
                    let archive = !e.is_dir() && archives.as_ref().is_some_and(|a| (a.is_archive)(&e.name));
                    if (criteria.descends(e, 1) || archive) && below {
                        roots.push(Root { path: path::join(&root, &e.name, &sep), archive, file: None });
                        prefixes.push(e.name.clone());
                    }
                }
            }
        }
        let finder = Finder::start_with(host, roots, None, search, archives, waker);
        let stats = finder.stats();
        let archived = Default::default();
        FindResults { root, names, description, criteria, selection, finder, stats, sep, prefixes, seed, archived, ended: false }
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
        self.finder.started
    }

    pub fn stop(&self) {
        self.finder.stop();
    }

    /// What was found since last time, named with their folder relative to
    /// the folder searched, and whether the search is over now.
    pub fn poll(&mut self) -> (Vec<Entry>, bool) {
        let found = self.finder.take_found();
        self.stats = self.finder.stats();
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
        if dir == self.root {
            return Some(String::new());
        }
        let prefix = path::join(&self.root, "", &self.sep);
        dir.strip_prefix(prefix.as_str()).filter(|r| !r.is_empty()).map(str::to_owned)
    }

    /// Whether it runs (and where it is), is done or was stopped.
    pub fn status_text(&self) -> String {
        let s = &self.stats;
        if s.running {
            if s.current.is_empty() { "searching…".to_owned() } else { format!("searching {}…", s.current) }
        } else if s.limited {
            format!("stopped at {} results", find::MAX_RESULTS)
        } else if s.stopped {
            "stopped".to_owned()
        } else {
            "done".to_owned()
        }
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

/// Height of the fields: the search box's.
const FIELD_H: f32 = 20.0;
/// Room between a field's border and its text.
const FIELD_PAD: f32 = 6.0;

/// A field's box, drawn as the search box's: filled, with a border that
/// is the accent's while it has the keyboard.
fn field_frame(ui: &Ui, rect: Rect, theme: &Theme, focused: bool) {
    let stroke = if focused { Stroke::new(1.5_f32, theme.accent) } else { Stroke::new(1.0_f32, theme.border) };
    ui.painter().rect(rect, 5.0, theme.raised, stroke, egui::StrokeKind::Inside);
}

/// A text field `width` wide, looking like the search box.
fn field(ui: &mut Ui, theme: &Theme, id: Id, text: &mut String, width: f32, hint: &str) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::hover());
    field_frame(ui, rect, theme, ui.memory(|m| m.has_focus(id)));
    let edit = egui::TextEdit::singleline(&mut *text)
        .id(id)
        .font(FontId::proportional(FIELD_FONT))
        .text_color(theme.text)
        .hint_text(RichText::new(hint).size(FIELD_FONT).color(theme.faint))
        .frame(egui::Frame::NONE)
        .margin(Margin::ZERO)
        .desired_width(width - 2.0 * FIELD_PAD);
    let line = text_line(ui, rect, rect.left() + FIELD_PAD, rect.right() - FIELD_PAD);
    let out = ui
        .scope_builder(UiBuilder::new().max_rect(line), |ui| {
            ui.visuals_mut().text_cursor.stroke = Stroke::NONE;
            edit.show(ui)
        })
        .inner;
    draw_caret(ui, &out, text, rect, theme);
    out.response.response
}

/// The text cursor of a field, drawn as the search box's: egui's runs the
/// whole height of the line (above the letters too), which looks too high
/// in a field this low. Blinks as the search box's does.
fn draw_caret(ui: &mut Ui, out: &egui::text_edit::TextEditOutput, text: &str, field: Rect, theme: &Theme) {
    if !out.response.response.has_focus() {
        return;
    }
    let Some(range) = out.cursor_range else { return };
    let index: usize = range.primary.index.into();
    let before: String = text.chars().take(index).collect();
    let w = ui.fonts_mut(|f| f.layout_no_wrap(before, FontId::proportional(FIELD_FONT), egui::Color32::WHITE).size().x);
    let x = (out.galley_pos.x + w).round();
    if crate::caret::visible(ui.ctx(), (field.min.x as i32, field.min.y as i32, text, index)) {
        let h = 15.0_f32.min(field.height() - 8.0);
        let c = field.center().y;
        ui.painter().with_clip_rect(field).vline(x, c - h / 2.0..=c + h / 2.0, Stroke::new(1.5_f32, theme.accent));
    }
}

/// A text field `width` wide, looking like the search box, with `status`
/// (what is wrong) in red at its right end, as the search box says it,
/// and the text red then.
fn status_field(ui: &mut Ui, theme: &Theme, id: Id, text: &mut String, width: f32, hint: &str, status: Option<&str>) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::hover());
    field_frame(ui, rect, theme, ui.memory(|m| m.has_focus(id)));
    let mut right = rect.right() - FIELD_PAD;
    if let Some(status) = status {
        let at = pos2(right, rect.center().y);
        let shown = ui.painter().text(at, Align2::RIGHT_CENTER, status, FontId::proportional(12.0), theme.error);
        right = shown.left() - 10.0;
    }
    let color = if status.is_some() { theme.error } else { theme.text };
    let edit = egui::TextEdit::singleline(&mut *text)
        .id(id)
        .font(FontId::proportional(FIELD_FONT))
        .text_color(color)
        .hint_text(RichText::new(hint).size(FIELD_FONT).color(theme.faint))
        .frame(egui::Frame::NONE)
        .margin(Margin::ZERO)
        .desired_width((right - rect.left() - FIELD_PAD).max(10.0));
    let line = text_line(ui, rect, rect.left() + FIELD_PAD, right);
    let out = ui
        .scope_builder(UiBuilder::new().max_rect(line), |ui| {
            ui.visuals_mut().text_cursor.stroke = Stroke::NONE;
            edit.show(ui)
        })
        .inner;
    draw_caret(ui, &out, text, rect, theme);
    out.response.response
}

/// Where a field's line of text goes: from `left` to `right`, as tall as
/// a line of the fields' font, in the middle of `field`.
fn text_line(ui: &mut Ui, field: Rect, left: f32, right: f32) -> Rect {
    let h = ui.fonts_mut(|f| f.layout_no_wrap("Ag".to_owned(), FontId::proportional(FIELD_FONT), egui::Color32::WHITE).size().y);
    let top = (field.center().y - h / 2.0).round();
    Rect::from_min_max(pos2(left, top), pos2(right, top + h))
}

/// A dropdown `width` wide, looking like the fields, with the columns'
/// sort triangle: a click, Enter or Space opens the list of `options`
/// under it; ↑ / ↓ go to the one before or after.
fn dropdown<T: Copy + PartialEq>(ui: &mut Ui, theme: &Theme, id: Id, value: &mut T, options: &[(T, &str)], width: f32) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::CLICK.union(Sense::FOCUSABLE));
    let mut open = ui.ctx().data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    let focused = r.has_focus();
    if focused {
        let filter = egui::EventFilter { tab: false, horizontal_arrows: false, vertical_arrows: true, escape: false };
        ui.memory_mut(|m| m.set_focus_lock_filter(r.id, filter));
    }
    let current = options.iter().position(|(v, _)| v == value).unwrap_or(0);
    if r.clicked() {
        // Opened with the mouse: the keyboard comes along, for ↑ ↓.
        r.request_focus();
    }
    if r.clicked() || (focused && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter) || i.consume_key(Modifiers::NONE, Key::Space))) {
        open = !open;
    }
    // Open or not: with the list open, the one chosen is lit in it.
    if focused {
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
            *value = options[(current + 1).min(options.len() - 1)].0;
        }
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
            *value = options[current.saturating_sub(1)].0;
        }
    }
    let fill = if r.hovered() { theme.hover } else { theme.raised };
    let stroke = if focused || open { Stroke::new(1.5_f32, theme.accent) } else { Stroke::new(1.0_f32, theme.border) };
    ui.painter().rect(rect, 5.0, fill, stroke, egui::StrokeKind::Inside);
    let label = options.iter().find(|(v, _)| v == value).map_or("", |(_, l)| *l);
    // The text, ending in … if it doesn't fit (then in full on hover).
    let font = FontId::proportional(FIELD_FONT);
    let room = (rect.width() - FIELD_PAD - 20.0).max(0.0);
    let full = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), font.clone(), theme.text).size().x);
    let mut job = egui::text::LayoutJob::single_section(label.to_owned(), egui::TextFormat::simple(font, theme.text));
    job.wrap = egui::text::TextWrapping::truncate_at_width(room);
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    ui.painter().galley(pos2(rect.left() + FIELD_PAD, rect.center().y - galley.size().y / 2.0), galley, theme.text);
    crate::panel::triangle(ui.painter(), pos2(rect.right() - 10.0, rect.center().y), true, theme.muted);
    ui.ctx().accesskit_node_builder(r.id, |b| {
        b.set_role(egui::accesskit::Role::ComboBox);
        b.set_value(label);
    });
    let r = if full > room { r.on_hover_text(label) } else { r };
    if open {
        let mut picked = None;
        let area = egui::Area::new(id.with("list"))
            .order(egui::Order::Foreground)
            .fixed_pos(rect.left_bottom() + vec2(0.0, 2.0))
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(rect.width() - 12.0);
                    for (v, l) in options {
                        if ui.selectable_label(v == value, RichText::new(*l).size(FIELD_FONT).color(theme.text)).clicked() {
                            picked = Some(*v);
                        }
                    }
                });
            });
        if let Some(v) = picked {
            *value = v;
            open = false;
        } else if ui.input(|i| i.pointer.any_click()) && !area.response.contains_pointer() && !r.clicked() {
            open = false;
        }
    }
    ui.ctx().data_mut(|d| d.insert_temp(id, open));
    r
}

/// Dropdowns, checkboxes and buttons drawn from here on in `ui` look like
/// the fields: as tall, filled the same, with the same border.
fn fieldlike(ui: &mut Ui, theme: &Theme) {
    ui.spacing_mut().button_padding = vec2(FIELD_PAD, 1.0);
    ui.spacing_mut().interact_size.y = FIELD_H;
    let v = ui.visuals_mut();
    for (w, border) in [
        (&mut v.widgets.inactive, theme.border),
        (&mut v.widgets.hovered, theme.border),
        (&mut v.widgets.active, theme.accent),
        (&mut v.widgets.open, theme.accent),
    ] {
        w.corner_radius = egui::CornerRadius::same(5);
        w.bg_stroke = Stroke::new(1.0_f32, border);
        w.fg_stroke.color = theme.text;
        w.expansion = 0.0;
    }
    v.widgets.inactive.weak_bg_fill = theme.raised;
    v.widgets.inactive.bg_fill = theme.raised;
    v.widgets.hovered.weak_bg_fill = theme.hover;
    v.widgets.hovered.bg_fill = theme.hover;
    v.widgets.active.weak_bg_fill = theme.hover;
    v.widgets.open.weak_bg_fill = theme.raised;
}

/// An item of a dropdown of checkboxes.
struct Check<'a> {
    label: &'a str,
    value: &'a mut bool,
    enabled: bool,
    /// What it means, on hover.
    hint: Option<&'a str>,
}

/// A dropdown of checkboxes, `width` wide, showing `text` (what is
/// checked), looking like the other dropdowns: a click, Enter or Space
/// opens it; with it open, ↑ / ↓ go from one checkbox to the next, Space
/// (or a click) checks or unchecks one, and Enter or Esc closes it.
fn check_dropdown(ui: &mut Ui, theme: &Theme, id: Id, items: &mut [Check<'_>], text: &str, width: f32) -> egui::Response {
    let (rect, r) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::CLICK.union(Sense::FOCUSABLE));
    let mut open = ui.ctx().data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    let lit_id = id.with("lit");
    let mut lit = ui.ctx().data(|d| d.get_temp::<usize>(lit_id)).unwrap_or(0).min(items.len().saturating_sub(1));
    let focused = r.has_focus();
    if focused {
        let filter = egui::EventFilter { tab: false, horizontal_arrows: false, vertical_arrows: true, escape: false };
        ui.memory_mut(|m| m.set_focus_lock_filter(r.id, filter));
    }
    if r.clicked() {
        r.request_focus();
        open = !open;
    } else if focused && !open && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter) || i.consume_key(Modifiers::NONE, Key::Space)) {
        open = true;
    } else if focused && open {
        let n = items.len();
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
            lit = (lit + 1..n).find(|&k| items[k].enabled).unwrap_or(lit);
        }
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
            lit = (0..lit).rev().find(|&k| items[k].enabled).unwrap_or(lit);
        }
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Space)) && items[lit].enabled {
            *items[lit].value = !*items[lit].value;
        }
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            open = false;
        }
    }
    let fill = if r.hovered() { theme.hover } else { theme.raised };
    let stroke = if focused || open { Stroke::new(1.5_f32, theme.accent) } else { Stroke::new(1.0_f32, theme.border) };
    ui.painter().rect(rect, 5.0, fill, stroke, egui::StrokeKind::Inside);
    // The text, ending in … if it doesn't fit (then in full on hover).
    let font = FontId::proportional(FIELD_FONT);
    let room = rect.width() - FIELD_PAD - 20.0;
    let full = ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font.clone(), theme.text).size().x);
    let mut job = egui::text::LayoutJob::single_section(text.to_owned(), egui::TextFormat::simple(font, theme.text));
    job.wrap = egui::text::TextWrapping::truncate_at_width(room);
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    ui.painter().galley(pos2(rect.left() + FIELD_PAD, rect.center().y - galley.size().y / 2.0), galley, theme.text);
    crate::panel::triangle(ui.painter(), pos2(rect.right() - 10.0, rect.center().y), true, theme.muted);
    ui.ctx().accesskit_node_builder(r.id, |b| {
        b.set_role(egui::accesskit::Role::ComboBox);
        b.set_value(text);
    });
    let r = if full > room { r.on_hover_text(text) } else { r };
    if open {
        let area = egui::Area::new(id.with("list"))
            .order(egui::Order::Foreground)
            .fixed_pos(rect.left_bottom() + vec2(0.0, 2.0))
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let w = (rect.width() - 12.0).max(200.0);
                    for (k, item) in items.iter_mut().enumerate() {
                        let sense = if item.enabled { Sense::click() } else { Sense::hover() };
                        let (row, resp) = ui.allocate_exact_size(vec2(w, 24.0), sense);
                        let p = ui.painter();
                        if item.enabled && (resp.hovered() || (focused && k == lit)) {
                            p.rect_filled(row, 4.0, theme.hover);
                        }
                        let on = *item.value;
                        let color = if item.enabled { theme.text } else { theme.disabled };
                        let b = Rect::from_center_size(pos2(row.left() + 14.0, row.center().y), vec2(13.0, 13.0));
                        let (box_fill, box_stroke) = if on && item.enabled { (theme.accent, theme.accent) } else { (theme.raised, theme.border) };
                        p.rect(b, 3.0, box_fill, Stroke::new(1.0_f32, box_stroke), egui::StrokeKind::Inside);
                        if on {
                            let mark = if !item.enabled { theme.disabled } else if theme.dark { egui::Color32::from_rgb(0x0b, 0x12, 0x20) } else { egui::Color32::WHITE };
                            let stroke = Stroke::new(1.8_f32, mark);
                            p.line_segment([b.left_center() + vec2(2.5, 0.0), b.center_bottom() + vec2(-1.0, -3.0)], stroke);
                            p.line_segment([b.center_bottom() + vec2(-1.0, -3.0), b.right_top() + vec2(-2.5, 3.0)], stroke);
                        }
                        p.text(pos2(b.right() + 8.0, row.center().y), Align2::LEFT_CENTER, item.label, FontId::proportional(FIELD_FONT), color);
                        if resp.clicked() {
                            *item.value = !on;
                            lit = k;
                        }
                        if let Some(hint) = item.hint {
                            resp.on_hover_text(hint);
                        }
                    }
                });
            });
        if ui.input(|i| i.pointer.any_click()) && !area.response.contains_pointer() && !r.clicked() {
            open = false;
        }
    }
    ui.ctx().data_mut(|d| {
        d.insert_temp(id, open);
        d.insert_temp(lit_id, lit);
    });
    r
}

/// Least width of a button.
const BUTTON_W: f32 = 72.0;

/// What was done with the buttons at the bottom right.
#[derive(Default)]
struct Pressed {
    /// One of them has the keyboard.
    focus: bool,
    find: bool,
    stop: bool,
    close: bool,
}

/// Find (and Stop, while a search runs) and Close, right to left in `ui`;
/// narrower, sharing the room, when it is short of their usual width.
fn action_buttons(ui: &mut Ui, theme: &Theme, running: bool) -> Pressed {
    let mut p = Pressed::default();
    let count = if running { 3.0 } else { 2.0 };
    let spacing = ui.spacing().item_spacing.x;
    let w = ((ui.available_width() - (count - 1.0) * spacing) / count).clamp(44.0, BUTTON_W);
    let b = sized_button(ui, theme, "Find", true, w);
    p.focus |= b.has_focus();
    p.find = b.clicked();
    if running {
        let b = sized_button(ui, theme, "Stop", false, w);
        p.focus |= b.has_focus();
        p.stop = b.clicked();
    }
    let b = sized_button(ui, theme, "Close", false, w).on_hover_text("Back to the folder");
    p.focus |= b.has_focus();
    p.close = b.clicked();
    p
}

/// Width of the field of Levels below, and the room between it and its label.
const LEVELS_FIELD_W: f32 = 44.0;
const LEVELS_GAP: f32 = 12.0;
/// The Size fields; Modified's dropdown, how many, and of what.
const SIZE_FIELD_W: f32 = 72.0;
const WHEN_W: f32 = 120.0;
const WHEN_N_W: f32 = 44.0;
const WHEN_UNIT_W: f32 = 84.0;
/// The narrowest a dropdown gets (its text ends in … then).
const MIN_DROPDOWN_W: f32 = 40.0;

/// "at least" (or, `most`, "at most"), taking `width` at least (so fields
/// one under the other line up).
fn size_words(ui: &mut Ui, theme: &Theme, most: bool, width: f32) {
    let words = if most { "at most" } else { "at least" };
    let width = width.max(text_width(ui, theme, words));
    let (rect, _) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::hover());
    ui.painter().text(pos2(rect.left(), rect.center().y), Align2::LEFT_CENTER, words, FontId::proportional(12.5), theme.text);
}

/// How wide `s` is as the text between a row's fields.
fn text_width(ui: &mut Ui, theme: &Theme, s: &str) -> f32 {
    ui.fonts_mut(|f| f.layout_no_wrap(s.to_owned(), FontId::proportional(12.5), theme.text).size().x)
}

/// How much of a row Levels below and its field take (with the room
/// before them).
fn levels_width(ui: &mut Ui, theme: &Theme) -> f32 {
    let label = ui.fonts_mut(|f| f.layout_no_wrap("Levels below".to_owned(), FontId::proportional(12.5), theme.text).size().x);
    16.0 + label + LEVELS_GAP + LEVELS_FIELD_W + ui.spacing().item_spacing.x
}

/// More / Less: a plain button (as `button` draws one) with the columns'
/// sort triangle after its label: down for More (opens), up for Less.
fn more_button(ui: &mut Ui, theme: &Theme, more: bool) -> egui::Response {
    let label = if more { "Less" } else { "More" };
    let font = FontId::proportional(13.0);
    let enabled = ui.is_enabled();
    let color = if enabled { theme.text } else { theme.disabled };
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), font, color));
    let (gap, tri) = (7.0, 7.0); // label to triangle; the triangle's width
    let content = galley.size().x + gap + tri;
    let size = vec2((content + 24.0).max(BUTTON_W), FIELD_H + 2.0);
    let state = dialog::pointer_state(ui, ui.next_auto_id());
    let sense = if enabled { Sense::CLICK.union(Sense::FOCUSABLE) } else { Sense::hover() };
    let (rect, r) = ui.allocate_exact_size(size, sense);
    let fill = if enabled { dialog::plain_fill(theme, state) } else { egui::Color32::TRANSPARENT };
    ui.painter().rect(rect, 5.0, fill, Stroke::new(1.0_f32, theme.border), egui::StrokeKind::Inside);
    let left = rect.center().x - content / 2.0;
    let text_pos = pos2(left, rect.center().y - galley.size().y / 2.0);
    ui.painter().galley(text_pos, galley, color);
    let tri_color = if enabled { theme.muted } else { theme.disabled };
    crate::panel::triangle(ui.painter(), pos2(left + content - tri / 2.0, rect.center().y + 1.0), !more, tri_color);
    dialog::focus_ring(ui, &r, theme);
    ui.ctx().accesskit_node_builder(r.id, |b| {
        b.set_role(egui::accesskit::Role::Button);
        b.set_label(label);
    });
    // (Enter or Space with the keyboard on it click it, as egui does for
    // any focusable widget that can be clicked.)
    r
}

/// A button like the dialogs' (filled with the accent if `primary`), at
/// least `width` wide.
fn sized_button(ui: &mut Ui, theme: &Theme, label: &str, primary: bool, width: f32) -> egui::Response {
    let state = dialog::pointer_state(ui, ui.next_auto_id());
    let widget = if primary {
        let on_fill = if theme.dark { egui::Color32::from_rgb(0x0b, 0x12, 0x20) } else { egui::Color32::WHITE };
        egui::Button::new(RichText::new(label).size(13.0).color(on_fill).strong()).fill(dialog::filled(theme, theme.accent, state)).stroke(Stroke::NONE)
    } else {
        egui::Button::new(RichText::new(label).size(13.0).color(theme.text)).fill(dialog::plain_fill(theme, state)).stroke(Stroke::new(1.0_f32, theme.border))
    };
    let r = ui.add(widget.corner_radius(5).min_size(vec2(width, FIELD_H + 2.0)));
    dialog::focus_ring(ui, &r, theme);
    r
}
