//! The Properties window (Alt+Enter): what the plugin knows about the
//! selected items, on tabs laid out from its declarations (see
//! [`xcmd_protocol::PropDecl`]), and changing what it allows.
//!
//! * One item: every property with its value. Several: a value the same
//!   for all is shown, one that differs is *mixed* (an empty field, a
//!   checkbox with a dash), and left alone stays each item's own.
//! * Edits are relative (see [`xcmd_core::props`]); the footer says in
//!   words what Apply will do.
//! * What can't be undone (inside folders, or a property the plugin marks
//!   with `confirm`) is confirmed in the window first, with the item count;
//!   the rest is applied at once, and Ctrl+Z undoes it.
//! * The General tab works for every plugin: the columns of the item, and
//!   folder sizes where the plugin adds them up.

use crate::autoscroll::Area as _;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use eframe::egui::{self, pos2, vec2, FontId, Id, Key, Modifiers, Rect, RichText, Sense, Stroke, Ui};
use xcmd_core::props::{self, mode, Edit, Merged, Selection};
use xcmd_protocol::{group, Choice, Kind, Principal, PropDecl, PropType, PropValue};

use crate::dialog::{self, Button};
use crate::find_dlg;
use crate::fmt;
use crate::theme::Theme;

/// The size it opens at; it grows to its contents (see `wanted_height`)
/// up to `MAX_HEIGHT`, until the user resizes it.
pub const SIZE: egui::Vec2 = egui::Vec2::new(580.0, 380.0);
pub const MIN_SIZE: egui::Vec2 = egui::Vec2::new(460.0, 320.0);
pub const MAX_HEIGHT: f32 = 760.0;

/// The header with the item's name and folder, as the viewer's.
const HEADER_H: f32 = 38.0;
/// The band with the tabs under it, across the window, and the tabs in it.
const TABS_H: f32 = 34.0;
const TAB_H: f32 = 28.0;
/// Rounding of the current tab's top corners (as the panels' tabs).
const TAB_ROUND: f32 = 6.0;

/// What the user did in the window, for the app to carry out.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Close,
    /// Apply the edits (OK: and close after).
    Apply { close: bool },
    /// Yes to applying what can't be undone.
    Confirmed,
    Stop,
    Answer { q: u64, choice: String, all: bool },
    /// Users or groups whose name starts with `prefix`, for owner field `key`.
    Principals { key: String, prefix: String },
    /// The system's own Properties window (Windows), on its first page.
    System,
}

/// A question from the plugin while applying.
pub struct Question {
    pub q: u64,
    pub message: String,
    pub choices: Vec<Choice>,
    pub all_allowed: bool,
    pub for_all: bool,
}

pub enum Stage {
    Edit,
    /// Asking before what can't be undone.
    Confirm,
    Running,
    Asking(Question),
    Stopping,
    /// Ended with skipped items or an error: said in the window.
    Ended { changed: u64, skipped: u64, error: Option<String> },
}

/// What a `size` request found in the selected folders.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Inside {
    pub files: u64,
    pub folders: u64,
    pub bytes: u64,
    /// Every folder answered.
    pub complete: bool,
}

/// A line of the General tab.
pub struct Line {
    pub label: String,
    pub value: String,
}

/// What the window is opened with.
pub struct Setup {
    pub id: u64,
    pub plugin: usize,
    pub dir: String,
    pub sep: String,
    /// (name, kind) of each item.
    pub items: Vec<(String, Kind)>,
    /// The General tab's lines from the listing (type, columns…).
    pub general: Vec<Line>,
    /// Bytes of the selected files (folders: from `size`).
    pub file_bytes: u64,
    pub decls: Vec<PropDecl>,
    /// The plugin answers `props` (else only the General tab, and what the
    /// app filled in).
    pub can_read: bool,
    /// The plugin changes properties (`set_props`, or `set_mtime` alone).
    pub can_set: bool,
    pub can_principals: bool,
    /// The system's Properties window can be opened (local, Windows).
    pub system: bool,
    /// Folder sizes are being added up.
    pub sizing: bool,
}

pub struct Properties {
    pub id: u64,
    pub plugin: usize,
    pub dir: String,
    pub sep: String,
    pub sel: Selection,
    pub general: Vec<Line>,
    file_bytes: u64,
    pub can_read: bool,
    pub can_set: bool,
    can_principals: bool,
    system: bool,
    /// Values are still coming.
    pub loading: bool,
    /// What is in the selected folders, as added up so far.
    pub inside: Option<Inside>,
    pub sizing: bool,
    tab: String,
    /// Text being typed, by property key (shown instead of the value).
    typed: HashMap<String, String>,
    /// Fields whose text can't be used (red).
    bad: HashSet<String>,
    /// Apply to everything inside the selected folders too.
    pub recurse: bool,
    /// Inside folders: exact modes for files and folders instead of the grid.
    split_mode: bool,
    files_mode: String,
    dirs_mode: String,
    x_only: bool,
    /// New map entries being typed: key → (name, value).
    map_new: HashMap<String, (String, String)>,
    /// Owner names offered for field `.0`.
    pub suggest: Option<(String, Vec<Principal>)>,
    pub stage: Stage,
    /// Progress while applying: done, total, current.
    pub progress: (u64, Option<u64>, Option<String>),
    /// Close when applying is done.
    pub close_after: bool,
    pub has_focus: bool,
    focus_first: bool,
    /// The tabs' focus ring shows: they got the focus from the keyboard
    /// (not when the window opens with it there, nor from a click).
    strip_ring: bool,
    /// The ids of the widgets drawn this frame, and of its text fields
    /// (to tell whether the window has the keyboard, and Enter is a field's).
    seen: RefCell<Vec<Id>>,
    texts: RefCell<Vec<Id>>,
    /// The height its contents need (see `ui`), for the window to grow to.
    pub wanted_height: f32,
}

impl Properties {
    pub fn new(s: Setup) -> Self {
        let mut sel = Selection::new(s.decls, s.items);
        sel.edits.clear();
        let tab = group::GENERAL.to_owned();
        Properties {
            id: s.id,
            plugin: s.plugin,
            dir: s.dir,
            sep: s.sep,
            sel,
            general: s.general,
            file_bytes: s.file_bytes,
            loading: s.can_read,
            can_read: s.can_read,
            can_set: s.can_set,
            can_principals: s.can_principals,
            system: s.system,
            inside: None,
            sizing: s.sizing,
            tab,
            typed: HashMap::new(),
            bad: HashSet::new(),
            recurse: false,
            split_mode: false,
            files_mode: "644".into(),
            dirs_mode: "755".into(),
            x_only: false,
            map_new: HashMap::new(),
            suggest: None,
            stage: Stage::Edit,
            progress: (0, None, None),
            close_after: false,
            has_focus: false,
            focus_first: true,
            strip_ring: false,
            seen: RefCell::new(Vec::new()),
            texts: RefCell::new(Vec::new()),
            wanted_height: SIZE.y,
        }
    }

    /// The window's title: the item's name, or how many.
    pub fn title(&self) -> String {
        match self.sel.items.as_slice() {
            [one] => format!("Properties — {}", one.name),
            items => format!("Properties — {}", items_text(items.iter().filter(|i| i.kind == Kind::File).count(), items.iter().filter(|i| i.kind == Kind::Dir).count())),
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self.stage, Stage::Running | Stage::Asking(_) | Stage::Stopping)
    }

    /// The edits are done (or dropped): back to showing the values.
    pub fn reset_edits(&mut self) {
        self.sel.edits.clear();
        self.typed.clear();
        self.bad.clear();
        self.map_new.clear();
        self.recurse = false;
        self.split_mode = false;
    }

    /// Will Apply change what is inside folders?
    pub fn recursive(&self) -> bool {
        self.recurse && self.sel.counts().1 > 0 && self.sel.any_recursive()
    }

    /// Does applying need a yes first (see the module's notes)?
    pub fn needs_confirm(&self) -> bool {
        self.recursive() || !self.sel.confirm_texts().is_empty()
    }

    /// Changes the fields can't express yet (a typed value that isn't one).
    pub fn has_bad_fields(&self) -> bool {
        !self.bad.is_empty()
    }

    /// The tabs: General, then each group the plugin declares something
    /// for, in the order of its declarations.
    fn tabs(&self) -> Vec<String> {
        let mut tabs = vec![group::GENERAL.to_owned()];
        for d in &self.sel.decls {
            if !tabs.contains(&d.group) && self.decl_shown(d) {
                tabs.push(d.group.clone());
            }
        }
        tabs
    }

    /// Shown: some item has a value, or it can be set on some item.
    fn decl_shown(&self, d: &PropDecl) -> bool {
        self.sel.shows(&d.key) || (self.editable(d) && self.sel.items.iter().any(|i| d.applies_to(i.kind)) && !self.loading && !self.can_read)
    }

    fn editable(&self, d: &PropDecl) -> bool {
        self.can_set && d.editable() && matches!(self.stage, Stage::Edit)
    }

    /// Opens the window on the tab of group `g` (Change attributes…).
    pub fn show_tab(&mut self, g: &str) {
        self.tab = g.to_owned();
    }

    /// The first of these groups that has a tab, if any.
    pub fn first_tab_of(&self, groups: &[&str]) -> Option<String> {
        let tabs = self.tabs();
        groups.iter().find(|g| tabs.iter().any(|t| t == *g)).map(|g| g.to_string())
    }

    pub fn ui(&mut self, ui: &mut Ui, theme: &Theme, own_window: bool) -> Option<Action> {
        let ctx = ui.ctx().clone();
        self.seen.borrow_mut().clear();
        self.texts.borrow_mut().clear();
        let mut action = None;
        let keys = own_window || self.has_focus;
        // Escape closes an open ▾ menu first.
        if keys && !egui::Popup::is_any_open(&ctx) && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            return Some(match self.stage {
                Stage::Confirm => {
                    self.stage = Stage::Edit;
                    return None;
                }
                Stage::Running | Stage::Asking(_) => Action::Stop,
                _ => Action::Close,
            });
        }
        let footer_h = dialog::BUTTON.y + 2.0 * dialog::FOOTER_PAD + 1.0;
        let summary_h = 40.0;
        let full = ui.max_rect();
        let header = Rect::from_min_size(full.min, vec2(full.width(), HEADER_H));
        self.header(ui, theme, header);
        // The tabs, in a band across the window under the header.
        let tabs = self.tabs();
        if !tabs.contains(&self.tab) {
            self.tab = group::GENERAL.to_owned();
        }
        let tabs_h = if tabs.len() > 1 { TABS_H } else { 0.0 };
        if tabs.len() > 1 {
            let band = Rect::from_min_size(pos2(full.min.x, header.max.y), vec2(full.width(), tabs_h));
            self.tab_strip(ui, theme, &tabs, band);
        }
        let body = Rect::from_min_max(pos2(full.min.x, header.max.y + tabs_h), pos2(full.max.x, full.max.y - footer_h - summary_h));
        let inner = body.shrink2(vec2(dialog::PAD, 12.0));
        let mut body_ui = ui.new_child(egui::UiBuilder::new().max_rect(inner));
        let content = self.body(&mut body_ui, theme, &mut action);
        // As tall as the header, the tabs, this tab's contents, the line
        // saying what will change and the buttons need.
        self.wanted_height = (HEADER_H + tabs_h + 24.0 + content + summary_h + footer_h).ceil();

        // What Apply will do (or what is happening).
        let line = Rect::from_min_max(pos2(full.min.x + dialog::PAD, body.max.y), pos2(full.max.x - dialog::PAD, body.max.y + summary_h));
        let mut line_ui = ui.new_child(egui::UiBuilder::new().max_rect(line).layout(egui::Layout::top_down(egui::Align::Min)));
        self.status_line(&mut line_ui, theme, &mut action);

        let mut footer_ui = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_max(
            pos2(full.min.x + dialog::PAD, line.max.y),
            pos2(full.max.x - dialog::PAD, full.max.y),
        )));
        let enter = keys && ctx.input(|i| i.key_pressed(Key::Enter) && i.modifiers.is_none()) && !self.editing_text(&ctx);
        match &self.stage {
            Stage::Edit => {
                let changes = self.sel.has_changes();
                let ok_label = if self.needs_confirm() && changes { "OK…" } else { "OK" };
                let apply_label = if self.needs_confirm() && changes { "Apply…" } else { "Apply" };
                let ready = !self.has_bad_fields();
                let r = dialog::footer(
                    &mut footer_ui,
                    theme,
                    own_window,
                    &[
                        Button::plain(apply_label).enabled(ready && changes).left(),
                        Button::plain("Cancel"),
                        Button::primary(ok_label).enabled(ready),
                    ],
                );
                if r[2].clicked() || (enter && ready) {
                    action = Some(if changes { Action::Apply { close: true } } else { Action::Close });
                }
                if r[0].clicked() {
                    action = Some(Action::Apply { close: false });
                }
                if r[1].clicked() {
                    action = Some(Action::Close);
                }
            }
            Stage::Confirm => {
                let n = self.count_text();
                let label = format!("Apply to {n}");
                let r = dialog::footer(&mut footer_ui, theme, own_window, &[Button::plain("Back"), Button::danger(&label)]);
                if r[1].clicked() || enter {
                    action = Some(Action::Confirmed);
                }
                if r[0].clicked() {
                    self.stage = Stage::Edit;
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
            Stage::Ended { .. } => {
                let r = dialog::footer(&mut footer_ui, theme, own_window, &[Button::plain("Back"), Button::primary("Close")]);
                if r[1].clicked() || enter {
                    action = Some(Action::Close);
                }
                if r[0].clicked() {
                    self.stage = Stage::Edit;
                }
            }
        }
        self.has_focus = ctx.memory(|m| m.focused()).is_some_and(|f| self.owns(&ctx, f));
        action
    }

    fn owns(&self, _ctx: &egui::Context, id: Id) -> bool {
        self.seen.borrow().contains(&id)
    }

    /// The id of one of the window's widgets.
    fn id_of(&self, what: &str) -> Id {
        let id = Id::unique(("xcmd-properties", self.id, what));
        self.seen.borrow_mut().push(id);
        id
    }

    /// The id of one of its text fields.
    fn text_id(&self, what: &str) -> Id {
        let id = self.id_of(what);
        self.texts.borrow_mut().push(id);
        id
    }

    /// A text field of the window has the keyboard (Enter is its, not OK's).
    fn editing_text(&self, ctx: &egui::Context) -> bool {
        ctx.memory(|m| m.focused()).is_some_and(|f| self.texts.borrow().contains(&f))
    }

    /// "18 204 items", or "at least 9 000 items" while counting.
    fn count_text(&self) -> String {
        let named = self.sel.items.len() as u64;
        if !self.recursive() {
            return fmt::plural(named as usize, "item", "items");
        }
        match self.inside {
            Some(i) if i.complete => fmt::plural((named + i.files + i.folders) as usize, "item", "items"),
            Some(i) => format!("at least {}", fmt::plural((named + i.files + i.folders) as usize, "item", "items")),
            None => format!("{} and what is inside", fmt::plural(named as usize, "item", "items")),
        }
    }

    // ------------------------------------------------------------- body --

    /// The item's name (or how many items) and the folder they are in, as
    /// the viewer's header shows a file's; the whole path when hovered.
    fn header(&self, ui: &mut Ui, theme: &Theme, header: Rect) {
        let painter = ui.painter().clone();
        painter.hline(header.left()..=header.right(), header.bottom(), Stroke::new(1.0_f32, theme.border));
        let (files, dirs) = self.sel.counts();
        let (name, full) = match self.sel.items.as_slice() {
            [one] => (one.name.clone(), xcmd_core::path::join(&self.dir, &one.name, &self.sep)),
            _ => (items_text(files, dirs), self.dir.clone()),
        };
        let y = header.center().y;
        let max_w = (header.width() - 2.0 * dialog::PAD).max(30.0);
        let (galley, _) = crate::panel::elide_name(ui, &name, FontId::proportional(15.0), theme.text, false, max_w, &self.sep);
        let name_rect = Rect::from_min_size(pos2(header.left() + dialog::PAD, y - galley.size().y / 2.0), galley.size());
        painter.galley(name_rect.min, galley, theme.text);
        let mut hover = name_rect;
        let room = max_w - name_rect.width() - 14.0;
        if !self.dir.is_empty() && room > 40.0 {
            let galley = crate::panel::elide_start(ui, &self.dir, FontId::proportional(12.5), theme.muted, room);
            let at = pos2(name_rect.right() + 14.0, y - galley.size().y / 2.0);
            hover = hover.union(Rect::from_min_size(at, galley.size()));
            painter.galley(at, galley, theme.muted);
        }
        ui.interact(hover, self.id_of("#header"), Sense::hover()).on_hover_text(full);
    }

    /// The tabs and the current one's contents. Returns the height they
    /// need (all of the contents, even if scrolled).
    fn body(&mut self, ui: &mut Ui, theme: &Theme, action: &mut Option<Action>) -> f32 {
        let top = ui.cursor().top();
        if matches!(self.stage, Stage::Confirm | Stage::Running | Stage::Asking(_) | Stage::Stopping | Stage::Ended { .. }) {
            self.running_view(ui, theme, action);
            return ui.cursor().top() - top;
        }
        let above = ui.cursor().top() - top;
        let shown = egui::ScrollArea::vertical().id_salt(("xcmd-properties-scroll", self.id)).auto_shrink([false, false]).show_autoscroll(ui, |ui| {
            ui.set_width(ui.available_width() - 6.0);
            let tab = self.tab.clone();
            if tab == group::GENERAL {
                self.general_tab(ui, theme, action);
            }
            let decls: Vec<PropDecl> = self.sel.decls.iter().filter(|d| d.group == tab && self.decl_shown(d)).cloned().collect();
            let has_mode = decls.iter().any(|d| d.kind == PropType::Mode);
            // What can be changed first; then, set apart, what is only shown.
            let (changeable, shown_only): (Vec<&PropDecl>, Vec<&PropDecl>) = decls.iter().partition(|d| self.editable(d));
            if changeable.iter().any(|d| d.kind == PropType::DateTime) {
                ui.label(
                    RichText::new("Type a new date. Nothing changes until you press OK or Apply.")
                        .size(12.5)
                        .color(theme.muted),
                );
                ui.add_space(8.0);
            }
            for d in &changeable {
                self.property(ui, theme, d, action);
            }
            if !changeable.is_empty() && !shown_only.is_empty() && tab != group::GENERAL {
                ui.add_space(8.0);
            }
            for d in &shown_only {
                self.property(ui, theme, d, action);
            }
            if tab == group::PERMISSIONS && self.system {
                ui.add_space(8.0);
                if self.sel.items.len() == 1 {
                    if find_dlg::plain_button(ui, theme, "Open system properties…").clicked() {
                        *action = Some(Action::System);
                    }
                } else {
                    ui.label(RichText::new("Windows' Properties window shows one item at a time.").color(theme.muted));
                }
            }
            if self.editable_in_tab(&decls) {
                self.recurse_choice(ui, theme, has_mode);
            }
            if self.loading {
                ui.add_space(6.0);
                ui.label(RichText::new("Reading…").color(theme.muted));
            }
        });
        above + shown.content_size.y
    }

    fn editable_in_tab(&self, decls: &[PropDecl]) -> bool {
        self.sel.counts().1 > 0 && decls.iter().any(|d| self.editable(d) && d.recurse)
    }

    /// The tabs in `band`, drawn as the panels' tabs: the current one is
    /// the page's surface rising out of the line across the window, the
    /// others are names on the band, lit when hovered.
    fn tab_strip(&mut self, ui: &mut Ui, theme: &Theme, tabs: &[String], band: Rect) {
        let font = FontId::proportional(13.0);
        let widths: Vec<f32> = tabs
            .iter()
            .map(|t| (ui.fonts_mut(|f| f.layout_no_wrap(tab_label(t), font.clone(), theme.text).size().x) + 28.0).max(72.0))
            .collect();
        let painter = ui.painter().clone();
        painter.rect_filled(band, 0.0, dialog::band_fill(theme));
        let line = band.bottom() - 0.5;
        painter.hline(band.x_range(), line, Stroke::new(1.0_f32, theme.border));
        let id = self.id_of("#tabs");
        let strip = ui.interact(band, id, Sense::FOCUSABLE);
        let mut x = band.left() + dialog::PAD - 8.0;
        let current = tabs.iter().position(|t| *t == self.tab).unwrap_or(0);
        let mut current_rect = band;
        for (k, (t, w)) in tabs.iter().zip(&widths).enumerate() {
            let r = Rect::from_min_max(pos2(x, band.bottom() - TAB_H), pos2(x + w, line));
            x += w + 4.0;
            let resp = ui.interact(r, id.with(k), Sense::click());
            let on = k == current;
            resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, on, tab_label(t)));
            if on {
                current_rect = r;
                // The page's surface, open at the bottom where it joins it.
                let fill = Rect::from_min_max(r.min, r.max + vec2(0.0, 1.0));
                let round = egui::epaint::CornerRadiusF32 { nw: TAB_ROUND, ne: TAB_ROUND, sw: 0.0, se: 0.0 };
                painter.rect_filled(fill, round, theme.raised);
                let (l, rr, top, b) = (r.left() + 0.5, r.right() - 0.5, r.top() + 0.5, line);
                let mut points = vec![pos2(l, b)];
                points.extend(crate::panel::arc(pos2(l + TAB_ROUND, top + TAB_ROUND), TAB_ROUND, 180.0, 270.0));
                points.extend(crate::panel::arc(pos2(rr - TAB_ROUND, top + TAB_ROUND), TAB_ROUND, 270.0, 360.0));
                points.push(pos2(rr, b));
                painter.add(egui::Shape::line(points, Stroke::new(1.0_f32, theme.border)));
            } else if resp.hovered() {
                painter.rect_filled(r.shrink2(vec2(0.0, 3.0)), 6.0, theme.hover);
            }
            let color = if on { theme.text } else { theme.muted };
            painter.text(r.center(), egui::Align2::CENTER_CENTER, tab_label(t), font.clone(), color);
            if resp.clicked() {
                self.tab = t.clone();
            }
        }
        if strip.has_focus() {
            let (left, right, tab) = ui.input(|i| (i.key_pressed(Key::ArrowLeft), i.key_pressed(Key::ArrowRight), i.key_pressed(Key::Tab)));
            if (strip.gained_focus() && tab) || left || right {
                self.strip_ring = true;
            }
            if self.strip_ring {
                painter.rect_stroke(current_rect.shrink2(vec2(3.0, 3.0)), 4.0, Stroke::new(1.5_f32, theme.accent), egui::StrokeKind::Inside);
            }
            if left && current > 0 {
                self.tab = tabs[current - 1].clone();
            }
            if right && current + 1 < tabs.len() {
                self.tab = tabs[current + 1].clone();
            }
        }
        if !strip.has_focus() {
            self.strip_ring = false;
        }
        if self.focus_first {
            self.focus_first = false;
            ui.memory_mut(|m| m.request_focus(id));
        }
        // Ctrl+Tab / Ctrl+PgDn move between tabs, as in other dialogs.
        let (next, prev) = ui.input(|i| {
            (
                i.modifiers.command && (i.key_pressed(Key::PageDown) || (i.key_pressed(Key::Tab) && !i.modifiers.shift)),
                i.modifiers.command && (i.key_pressed(Key::PageUp) || (i.key_pressed(Key::Tab) && i.modifiers.shift)),
            )
        });
        if self.has_focus || strip.has_focus() {
            if next {
                self.tab = tabs[(current + 1) % tabs.len()].clone();
            }
            if prev {
                self.tab = tabs[(current + tabs.len() - 1) % tabs.len()].clone();
            }
        }
    }

    fn general_tab(&mut self, ui: &mut Ui, theme: &Theme, action: &mut Option<Action>) {
        let (files, dirs) = self.sel.counts();
        if self.sel.items.len() > 1 {
            row(ui, theme, "Items", &items_text(files, dirs));
        }
        for l in &self.general {
            row(ui, theme, &l.label, &l.value);
        }
        // Sizes: the files', and the folders' where they are added up.
        let size = match (dirs, self.inside) {
            (0, _) if files > 1 => Some(size_text(self.file_bytes)),
            (0, _) => None,
            (_, Some(i)) => {
                let total = self.file_bytes + i.bytes;
                let more = if i.complete { String::new() } else { " (adding up…)".into() };
                Some(format!("{}{more}  ·  {} files, {} folders inside", size_text(total), i.files, i.folders))
            }
            (_, None) if self.sizing => Some("Adding up…".into()),
            (_, None) => None,
        };
        if let Some(s) = size {
            row(ui, theme, "Size", &s);
        }
        if self.system && self.sel.items.len() == 1 {
            ui.add_space(8.0);
            if find_dlg::plain_button(ui, theme, "Open system properties…").clicked() {
                *action = Some(Action::System);
            }
        }
        if !self.sel.decls.iter().any(|d| d.group == group::GENERAL && self.sel.shows(&d.key)) {
            return;
        }
        ui.add_space(6.0);
    }

    /// "Apply to: the selected items only / also inside the folders".
    fn recurse_choice(&mut self, ui: &mut Ui, theme: &Theme, has_mode: bool) {
        ui.add_space(12.0);
        ui.separator();
        ui.add_space(6.0);
        let id = self.id_of("#recurse");
        let mut inside = self.recurse;
        find_dlg::checkbox(
            ui,
            theme,
            id,
            &mut inside,
            "Also change everything inside the selected folders",
            Some('i'),
            true,
            Some("Links inside are changed themselves, never what they point to. This can't be undone."),
        );
        self.recurse = inside;
        if self.recurse && has_mode && self.sel.decl("mode").is_some_and(|d| self.editable(d)) {
            ui.add_space(4.0);
            let mut split = self.split_mode;
            find_dlg::checkbox(
                ui,
                theme,
                self.id_of("#split"),
                &mut split,
                "Set exact permissions, one for files and one for folders",
                Some('e'),
                true,
                None,
            );
            if split != self.split_mode {
                self.split_mode = split;
                self.update_split_mode();
            }
            if self.split_mode {
                ui.horizontal(|ui| {
                    ui.add_space(23.0);
                    ui.label(RichText::new("Files").color(theme.text));
                    let ok = mode::parse(&self.files_mode).is_some();
                    let r = small_field(ui, theme, self.text_id("#files-mode"), &mut self.files_mode, 100.0, "644", !ok);
                    ui.add_space(12.0);
                    ui.label(RichText::new("Folders").color(theme.text));
                    let ok2 = mode::parse(&self.dirs_mode).is_some();
                    let r2 = small_field(ui, theme, self.text_id("#dirs-mode"), &mut self.dirs_mode, 100.0, "755", !ok2);
                    if r.changed() || r2.changed() {
                        self.update_split_mode();
                    }
                });
                ui.horizontal(|ui| {
                    ui.add_space(23.0);
                    let mut x = self.x_only;
                    find_dlg::checkbox(
                        ui,
                        theme,
                        self.id_of("#x-only"),
                        &mut x,
                        "Execute only for folders and files that already have it (X)",
                        Some('x'),
                        true,
                        None,
                    );
                    if x != self.x_only {
                        self.x_only = x;
                        self.update_split_mode();
                    }
                });
            }
        }
    }

    fn update_split_mode(&mut self) {
        if !self.split_mode {
            if matches!(self.sel.edit("mode"), Some(Edit::ModeExact { .. })) {
                self.sel.set_edit("mode", None);
            }
            self.bad.remove("mode");
            return;
        }
        match (mode::parse(&self.files_mode), mode::parse(&self.dirs_mode)) {
            (Some(files), Some(dirs)) => {
                self.bad.remove("mode");
                self.sel.set_edit("mode", Some(Edit::ModeExact { files, dirs, x_only: self.x_only }));
            }
            _ => {
                self.bad.insert("mode".into());
                self.sel.set_edit("mode", None);
            }
        }
    }

    // ------------------------------------------------------- properties --

    fn property(&mut self, ui: &mut Ui, theme: &Theme, d: &PropDecl, action: &mut Option<Action>) {
        let merged = self.sel.merged(&d.key).map_same(Clone::clone);
        let editable = self.editable(d);
        match (&d.kind, editable) {
            (PropType::Flag, _) => self.flag(ui, theme, d, &merged, editable),
            (PropType::Mode, _) => self.mode(ui, theme, d, editable),
            (PropType::Map, _) => self.map(ui, theme, d, &merged, editable),
            (PropType::DateTime, true) => self.datetime(ui, theme, d, &merged),
            (PropType::Choice, true) => self.choice(ui, theme, d, &merged),
            (PropType::Text | PropType::Number | PropType::Principal, true) => self.text(ui, theme, d, &merged, action),
            _ => {
                let shown = match &merged {
                    MergedOwned::Same(v) => value_text(d, v),
                    MergedOwned::Mixed => "(differs between items)".into(),
                    MergedOwned::Absent => return,
                };
                if shown.contains('\n') {
                    label_above(ui, theme, &d.label);
                    ui.add(egui::Label::new(RichText::new(shown).font(FontId::monospace(12.5)).color(theme.text)).selectable(true).wrap());
                    ui.add_space(6.0);
                } else {
                    row(ui, theme, &d.label, &shown);
                }
            }
        }
        // A checkbox has its hint on its line (see `flag`).
        if let Some(h) = d.hint.as_ref().filter(|_| !matches!(d.kind, PropType::Flag | PropType::Principal)) {
            if editable || d.kind == PropType::Text {
                ui.label(RichText::new(h).size(12.0).color(theme.muted));
                ui.add_space(4.0);
            }
        }
    }

    fn flag(&mut self, ui: &mut Ui, theme: &Theme, d: &PropDecl, merged: &MergedOwned, editable: bool) {
        let now = match (self.sel.edit(&d.key), merged) {
            (Some(Edit::Value(PropValue::Bool(b))), _) => Some(*b),
            (_, MergedOwned::Same(v)) => v.as_bool(),
            (_, MergedOwned::Mixed) => None,
            (_, MergedOwned::Absent) => return,
        };
        // Its hint (a short note) after it, on the same line, when it can
        // be changed.
        let r = ui
            .horizontal(|ui| {
                let r = tri_checkbox(ui, theme, self.id_of(&d.key), now, &d.label, editable);
                if let Some(h) = d.hint.as_ref().filter(|_| editable) {
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(RichText::new(format!("— {h}")).size(12.5).color(theme.muted)).truncate());
                }
                r
            })
            .inner;
        if r.clicked() && editable {
            // Off → on → off; mixed → on → off → mixed (each its own) again.
            let next = match now {
                None => Some(true),
                Some(true) => Some(false),
                Some(false) if matches!(merged, MergedOwned::Mixed) => None,
                Some(false) => Some(true),
            };
            // Back to what every item has: no edit.
            let next = next.filter(|b| !matches!(merged, MergedOwned::Same(v) if v.as_bool() == Some(*b)));
            self.sel.set_edit(&d.key, next.map(|b| Edit::Value(PropValue::Bool(b))));
        }
    }

    /// A date: its label, then one field in two parts, the date and where
    /// it comes from (`2026-12-10 14:03:22 │ Modified ▾`). The second
    /// part is a dropdown: Now, or another of the item's dates (as it is
    /// before the change). A date from there shows greyed; typing makes it a
    /// typed date again.
    fn datetime(&mut self, ui: &mut Ui, theme: &Theme, d: &PropDecl, merged: &MergedOwned) {
        let others: Vec<PropDecl> =
            self.sel.decls.iter().filter(|o| o.kind == PropType::DateTime && o.key != d.key && self.sel.shows(&o.key)).cloned().collect();
        let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) as f64;
        // Where it comes from: its name, and the date it gives (None: each
        // item's own).
        let source: Option<(String, Option<f64>)> = match self.sel.edit(&d.key) {
            Some(Edit::Now) => {
                // The time ticks until it is applied.
                ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
                Some(("Now".to_owned(), Some(now())))
            }
            Some(Edit::From(k)) => others.iter().find(|o| o.key == *k).map(|o| {
                let v = match self.sel.merged(&o.key) {
                    Merged::Same(v) => v.as_f64(),
                    _ => None,
                };
                (o.label.clone(), v)
            }),
            _ => None,
        };
        ui.horizontal(|ui| {
            row_label(ui, theme, &d.label);
            let id = self.text_id(&d.key);
            let menu_id = self.id_of(&format!("{}-menu", d.key));
            let (rect, _) = ui.allocate_exact_size(vec2(DATE_W + SOURCE_W, FIELD_H), Sense::hover());
            let focused = ui.memory(|m| m.has_focus(id) || m.has_focus(menu_id));
            find_dlg::field_frame(ui, rect, theme, focused);
            let split = rect.left() + DATE_W;
            let left = rect.left() + find_dlg::FIELD_PAD;
            let hint = if matches!(merged, MergedOwned::Mixed) { "(differs)" } else { "YYYY-MM-DD HH:MM:SS" };
            match &source {
                None => {
                    let mut text = self.typed.get(&d.key).cloned().unwrap_or_else(|| match merged {
                        MergedOwned::Same(v) => v.as_f64().map(props::format_local_time).unwrap_or_default(),
                        _ => String::new(),
                    });
                    if find_dlg::text_aligned(ui, theme, id, rect, &mut text, left, split - 6.0, hint, theme.text, true, false).changed() {
                        self.set_typed_time(&d.key, text, merged);
                    }
                    if self.bad.contains(&d.key) {
                        ui.painter().rect_stroke(rect, 6.0, Stroke::new(1.5_f32, theme.error), egui::StrokeKind::Inside);
                    }
                }
                Some((_, value)) => {
                    // Greyed; clicked, it becomes a typed date, this one.
                    let mut text = match value {
                        Some(v) => props::format_local_time(*v),
                        None => "each item's own".to_owned(),
                    };
                    let r = find_dlg::text_aligned(ui, theme, id, rect, &mut text, left, split - 6.0, hint, theme.muted, true, false);
                    // (Not when tabbed through: only a click or typing.)
                    if r.clicked() || r.changed() {
                        self.sel.set_edit(&d.key, None);
                        let typed = if value.is_some() { text } else { String::new() };
                        self.set_typed_time(&d.key, typed, merged);
                    }
                }
            }
            // Where it comes from.
            let shown = source.as_ref().map_or("", |(name, _)| name.as_str());
            let menu = source_segment(ui, theme, menu_id, Rect::from_min_max(pos2(split, rect.top()), rect.max), shown);
            egui::Popup::menu(&menu).show(|ui| crate::menu_keys::keyboard(ui, |ui| {
                ui.set_min_width(SOURCE_W + 20.0);
                if ui.button("Now").clicked() {
                    self.typed.remove(&d.key);
                    self.bad.remove(&d.key);
                    self.sel.set_edit(&d.key, Some(Edit::Now));
                }
                for o in &others {
                    if ui.button(&o.label).clicked() {
                        self.typed.remove(&d.key);
                        self.bad.remove(&d.key);
                        self.sel.set_edit(&d.key, Some(Edit::From(o.key.clone())));
                    }
                }
            }));
            self.reset(ui, theme, &d.key);
        });
        ui.add_space(4.0);
    }

    fn set_typed_time(&mut self, key: &str, text: String, merged: &MergedOwned) {
        let shown = match merged {
            MergedOwned::Same(v) => v.as_f64().map(props::format_local_time).unwrap_or_default(),
            _ => String::new(),
        };
        if text.trim() == shown || (text.trim().is_empty() && matches!(merged, MergedOwned::Mixed)) {
            self.typed.remove(key);
            self.bad.remove(key);
            self.sel.set_edit(key, None);
            return;
        }
        match props::parse_local_time(&text) {
            Some(secs) => {
                self.bad.remove(key);
                self.sel.set_edit(key, Some(Edit::Value(PropValue::Int(secs))));
            }
            None => {
                self.bad.insert(key.to_owned());
                self.sel.set_edit(key, None);
            }
        }
        self.typed.insert(key.to_owned(), text);
    }

    fn choice(&mut self, ui: &mut Ui, theme: &Theme, d: &PropDecl, merged: &MergedOwned) {
        label_above(ui, theme, &d.label);
        let current = match (self.sel.edit(&d.key), merged) {
            (Some(Edit::Value(PropValue::Text(t))), _) => d.choices.iter().position(|c| c.key == *t).map(|i| i + 1),
            (_, MergedOwned::Same(PropValue::Text(t))) => d.choices.iter().position(|c| c.key == *t).map(|i| i + 1),
            _ => None,
        };
        let mut value = current.unwrap_or(0);
        let mut options: Vec<(usize, &str)> = Vec::new();
        if current.is_none() || matches!(merged, MergedOwned::Mixed) {
            options.push((0, if matches!(merged, MergedOwned::Mixed) { "(each its own)" } else { "(unknown)" }));
        }
        options.extend(d.choices.iter().enumerate().map(|(i, c)| (i + 1, c.label.as_str())));
        ui.horizontal(|ui| {
            let before = value;
            find_dlg::dropdown(ui, theme, self.id_of(&d.key), &mut value, &options, 240.0);
            if value != before {
                let original = match merged {
                    MergedOwned::Same(PropValue::Text(t)) => Some(t.clone()),
                    _ => None,
                };
                let edit = (value > 0)
                    .then(|| d.choices[value - 1].key.clone())
                    .filter(|k| Some(k) != original.as_ref())
                    .map(|k| Edit::Value(PropValue::Text(k)));
                self.sel.set_edit(&d.key, edit);
            }
            self.reset(ui, theme, &d.key);
        });
        ui.add_space(6.0);
    }

    fn text(&mut self, ui: &mut Ui, theme: &Theme, d: &PropDecl, merged: &MergedOwned, action: &mut Option<Action>) {
        // An owner or a group: a short field after its label, its hint
        // after it; other text: the label above a wide field.
        let inline = d.kind == PropType::Principal;
        if !inline {
            label_above(ui, theme, &d.label);
        }
        let id = self.text_id(&d.key);
        let shown = match merged {
            MergedOwned::Same(v) => value_text(d, v),
            _ => String::new(),
        };
        let mut text = self.typed.get(&d.key).cloned().unwrap_or_else(|| shown.clone());
        let hint = if matches!(merged, MergedOwned::Mixed) { "(differs between items)" } else { "" };
        let mut changed = false;
        ui.horizontal(|ui| {
            if inline {
                row_label(ui, theme, &d.label);
            }
            let width = if inline { 110.0 } else { (ui.available_width() - 40.0).min(380.0) };
            let r = small_field(ui, theme, id, &mut text, width, hint, self.bad.contains(&d.key));
            changed = r.changed();
            self.reset(ui, theme, &d.key);
            // Cut short to the window (in full when hovered).
            if let Some(h) = d.hint.as_ref().filter(|_| inline) {
                ui.add(egui::Label::new(RichText::new(h).size(12.5).color(theme.muted)).truncate());
            }
        });
        if changed {
            if text == shown {
                self.typed.remove(&d.key);
                self.bad.remove(&d.key);
                self.sel.set_edit(&d.key, None);
            } else {
                let edit = match d.kind {
                    PropType::Number => text.trim().parse::<f64>().ok().map(|n| {
                        if n.fract() == 0.0 { PropValue::Int(n as i64) } else { PropValue::Float(n) }
                    }),
                    PropType::Principal => (!text.trim().is_empty()).then(|| PropValue::Text(text.trim().to_owned())),
                    _ => Some(PropValue::Text(text.clone())),
                };
                match edit {
                    Some(v) => {
                        self.bad.remove(&d.key);
                        self.sel.set_edit(&d.key, Some(Edit::Value(v)));
                    }
                    None => {
                        self.bad.insert(d.key.clone());
                        self.sel.set_edit(&d.key, None);
                    }
                }
                self.typed.insert(d.key.clone(), text.clone());
                if d.kind == PropType::Principal && self.can_principals {
                    *action = Some(Action::Principals { key: d.key.clone(), prefix: text.trim().to_owned() });
                }
            }
        }
        // Owners whose name starts with what is typed.
        let focused = ui.memory(|m| m.has_focus(id));
        if d.kind == PropType::Principal && focused && self.typed.contains_key(&d.key) {
            if let Some((key, list)) = &self.suggest {
                if *key == d.key && !list.is_empty() {
                    let mut picked = None;
                    if inline {
                        ui.add_space(0.0);
                    }
                    egui::Frame::NONE.fill(theme.panel).corner_radius(6).inner_margin(6).show(ui, |ui| {
                        for p in list.iter().take(8) {
                            let name = p.name.clone().unwrap_or_else(|| p.id.clone());
                            let label = format!("{name}  ({})", p.id);
                            if ui.selectable_label(false, RichText::new(label).color(theme.text)).clicked() {
                                picked = Some((p.clone(), name));
                            }
                        }
                    });
                    if let Some((p, name)) = picked {
                        self.typed.insert(d.key.clone(), name);
                        self.bad.remove(&d.key);
                        self.sel.set_edit(&d.key, Some(Edit::Value(PropValue::Principal { id: p.id, name: p.name })));
                        self.suggest = None;
                    }
                }
            }
        }
        ui.add_space(if inline { 2.0 } else { 6.0 });
    }

    /// The ↺ beside an edited field: back to the value(s) it had.
    fn reset(&mut self, ui: &mut Ui, theme: &Theme, key: &str) {
        // (The mode field has a second part, typed apart.)
        let octal = format!("{key}-octal");
        let edited = self.sel.edit(key).is_some() || self.typed.contains_key(key) || self.typed.contains_key(&octal);
        if dialog::reset_button(ui, theme, self.id_of(&format!("{key}-reset")), edited, "↺", "Keep the value it has") {
            self.sel.set_edit(key, None);
            self.typed.remove(key);
            self.typed.remove(&octal);
            self.bad.remove(key);
        }
    }

    fn mode(&mut self, ui: &mut Ui, theme: &Theme, d: &PropDecl, editable: bool) {
        if matches!(self.sel.merged(&d.key), Merged::Absent) {
            return;
        }
        // No heading: the tab says what it is.
        let grid = editable && !(self.recurse && self.split_mode);
        let (add, remove) = match self.sel.edit(&d.key) {
            Some(Edit::ModeBits { add, remove }) => (*add, *remove),
            _ => (0, 0),
        };
        let mut new_bits = (add, remove);
        let col = 70.0;
        let first = LABEL_W;
        // Header.
        let (rect, _) = ui.allocate_exact_size(vec2(first + 3.0 * col, 20.0), Sense::hover());
        for (k, h) in ["Read", "Write", "Execute"].into_iter().enumerate() {
            ui.painter().text(
                pos2(rect.left() + first + k as f32 * col, rect.center().y),
                egui::Align2::LEFT_CENTER,
                h,
                FontId::proportional(12.5),
                theme.muted,
            );
        }
        let owner = self.principal_name("owner");
        let group_name = self.principal_name("group");
        let who_labels = [
            owner.map_or("Owner".to_owned(), |n| format!("Owner ({n})")),
            group_name.map_or("Group".to_owned(), |n| format!("Group ({n})")),
            "Others".to_owned(),
        ];
        for (who, label) in who_labels.iter().enumerate() {
            let (rect, _) = ui.allocate_exact_size(vec2(first + 3.0 * col, 24.0), Sense::hover());
            let mut l = egui::text::LayoutJob::single_section(label.clone(), egui::TextFormat::simple(FontId::proportional(13.5), theme.text));
            l.wrap = egui::text::TextWrapping::truncate_at_width(first - 8.0);
            let g = ui.fonts_mut(|f| f.layout_job(l));
            ui.painter().galley(pos2(rect.left(), rect.center().y - g.size().y / 2.0), g, theme.text);
            for what in 0..3 {
                let bit = mode::bit(who, what);
                let cell = Rect::from_min_size(pos2(rect.left() + first + what as f32 * col, rect.top()), vec2(col, rect.height()));
                let mut cui = ui.new_child(egui::UiBuilder::new().max_rect(cell).layout(egui::Layout::left_to_right(egui::Align::Center)));
                let state = self.bit_state(bit, new_bits);
                let r = tri_checkbox(&mut cui, theme, self.id_of(&format!("mode-{bit}")), state, "", grid);
                if r.clicked() && grid {
                    new_bits = self.toggle_bit(bit, new_bits);
                }
            }
        }
        // The special bits.
        ui.horizontal(|ui| {
            row_label(ui, theme, "Special");
            for (bit, label) in [(mode::SETUID, "Set user ID"), (mode::SETGID, "Set group ID"), (mode::STICKY, "Sticky")] {
                let state = self.bit_state(bit, new_bits);
                let r = tri_checkbox(ui, theme, self.id_of(&format!("mode-{bit}")), state, label, grid);
                if r.clicked() && grid {
                    new_bits = self.toggle_bit(bit, new_bits);
                }
                ui.add_space(10.0);
            }
        });
        if new_bits != (add, remove) {
            let edit = (new_bits != (0, 0)).then_some(Edit::ModeBits { add: new_bits.0, remove: new_bits.1 });
            self.sel.set_edit(&d.key, edit);
            self.typed.remove(&d.key);
            self.typed.remove(&format!("{}-octal", d.key));
            self.bad.remove(&d.key);
        }
        // As a number or as text, or a change like chmod's.
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            row_label(ui, theme, "As text");
            // One field in two parts, `rw-r--r-- | 644`: either can be
            // typed, and the other follows it.
            let (sym_shown, oct_shown) = self.mode_parts();
            let sym_id = self.text_id(&format!("{}-text", d.key));
            let oct_id = self.text_id(&format!("{}-octal", d.key));
            let (rect, _) = ui.allocate_exact_size(vec2(MODE_SYM_W + MODE_OCT_W, FIELD_H), Sense::hover());
            let focused = ui.memory(|m| m.has_focus(sym_id) || m.has_focus(oct_id));
            find_dlg::field_frame(ui, rect, theme, focused);
            let split = rect.left() + MODE_SYM_W;
            ui.painter().vline(split, rect.top() + 6.0..=rect.bottom() - 6.0, Stroke::new(1.0_f32, theme.border));
            let pad = find_dlg::FIELD_PAD;
            let mixed = self.split_mode || matches!(self.sel.merged(&d.key), Merged::Mixed);
            let mut sym = self.typed.get(&d.key).cloned().unwrap_or_else(|| sym_shown.clone());
            let sym_hint = if mixed { "(differs) or u+x,go-w" } else { "" };
            let r = find_dlg::text_aligned(ui, theme, sym_id, rect, &mut sym, rect.left() + pad, split - 6.0, sym_hint, theme.text, grid, false);
            if r.changed() && grid {
                self.typed.remove(&format!("{}-octal", d.key));
                self.mode_typed(&d.key, sym, &sym_shown, false);
            }
            let oct_key = format!("{}-octal", d.key);
            let mut oct = self.typed.get(&oct_key).cloned().unwrap_or_else(|| oct_shown.clone());
            let oct_hint = if mixed { "(differs)" } else { "" };
            let r = find_dlg::text_aligned(ui, theme, oct_id, rect, &mut oct, split + pad, rect.right() - pad, oct_hint, theme.text, grid, false);
            if r.changed() && grid {
                self.typed.remove(&d.key);
                self.mode_typed(&d.key, oct, &oct_shown, true);
            }
            if self.bad.contains(&d.key) && !self.split_mode {
                ui.painter().rect_stroke(rect, 6.0, Stroke::new(1.5_f32, theme.error), egui::StrokeKind::Inside);
            }
            if grid {
                self.reset(ui, theme, &d.key);
            }
        });
        ui.add_space(12.0);
    }

    /// The two parts of the mode field: `rw-r--r--` and `644` (the edit's
    /// result if there is one), or a change in words and nothing when the
    /// items differ.
    fn mode_parts(&self) -> (String, String) {
        let exact = match (self.sel.edit("mode"), self.sel.merged("mode")) {
            (Some(Edit::ModeExact { files, dirs, .. }), _) if files == dirs => Some(*files),
            (Some(Edit::ModeBits { add, remove }), Merged::Same(v)) => Some((v.as_i64().unwrap_or(0) as u32 & !remove) | add),
            (Some(Edit::ModeBits { add, remove }), _) => return (mode::describe_change(*add, *remove), String::new()),
            (None, Merged::Same(v)) => Some(v.as_i64().unwrap_or(0) as u32 & 0o7777),
            _ => None,
        };
        exact.map_or_else(Default::default, |m| (mode::text(m), format!("{m:o}")))
    }

    /// A part of the mode field typed (`octal`: the number). Exact modes in
    /// either part; changes like `u+x,go-w` in the text part.
    fn mode_typed(&mut self, key: &str, text: String, shown: &str, octal: bool) {
        let typed_key = if octal { format!("{key}-octal") } else { key.to_owned() };
        if text.trim() == shown.trim() {
            self.typed.remove(&typed_key);
            self.bad.remove(key);
            self.sel.set_edit(key, None);
            return;
        }
        let edit = if octal {
            mode::parse_octal(&text).map(|m| Edit::ModeExact { files: m, dirs: m, x_only: false })
        } else if let Some(m) = mode::parse(&text) {
            Some(Edit::ModeExact { files: m, dirs: m, x_only: false })
        } else {
            mode::parse_change(&text).map(|(add, remove)| Edit::ModeBits { add, remove })
        };
        match edit {
            Some(e) => {
                self.bad.remove(key);
                self.sel.set_edit(key, Some(e));
            }
            None => {
                self.bad.insert(key.to_owned());
                self.sel.set_edit(key, None);
            }
        }
        self.typed.insert(typed_key, text);
    }

    /// A permission box: what the edit makes it, else what the items have
    /// (None: they differ).
    fn bit_state(&self, bit: u32, (add, remove): (u32, u32)) -> Option<bool> {
        if let Some(Edit::ModeExact { files, .. }) = self.sel.edit("mode") {
            return Some(files & bit != 0);
        }
        if add & bit != 0 {
            Some(true)
        } else if remove & bit != 0 {
            Some(false)
        } else {
            self.sel.mode_bit(bit)
        }
    }

    /// A click on a permission box: on, off, and (if the items differed)
    /// back to each its own.
    fn toggle_bit(&self, bit: u32, (add, remove): (u32, u32)) -> (u32, u32) {
        // 0: as the items have it, 1: on, 2: off.
        let now = if add & bit != 0 { 1 } else if remove & bit != 0 { 2 } else { 0 };
        let next = match (self.sel.mode_bit(bit), now) {
            (Some(false), 0) => 1,
            (Some(true), 0) => 2,
            (Some(_), _) => 0,
            (None, 0) => 1,
            (None, 1) => 2,
            (None, _) => 0,
        };
        let (add, remove) = (add & !bit, remove & !bit);
        match next {
            1 => (add | bit, remove),
            2 => (add, remove | bit),
            _ => (add, remove),
        }
    }

    fn principal_name(&self, key: &str) -> Option<String> {
        match self.sel.merged(key) {
            // A name only: a number is in the owner and group fields.
            Merged::Same(PropValue::Principal { id, name: Some(name) }) if name != id => Some(name.clone()),
            _ => None,
        }
    }

    fn map(&mut self, ui: &mut Ui, theme: &Theme, d: &PropDecl, merged: &MergedOwned, editable: bool) {
        label_above(ui, theme, &d.label);
        let (mut put, mut remove) = match self.sel.edit(&d.key) {
            Some(Edit::Map { put, remove }) => (put.clone(), remove.clone()),
            _ => Default::default(),
        };
        let before = (put.clone(), remove.clone());
        match merged {
            MergedOwned::Same(PropValue::Map(m)) => {
                if m.is_empty() && put.is_empty() {
                    ui.label(RichText::new("None").color(theme.muted));
                }
                for (k, v) in m {
                    let removed = remove.contains(k);
                    ui.horizontal(|ui| {
                        let shown = put.get(k).unwrap_or(v);
                        let color = if removed { theme.disabled } else { theme.text };
                        let mut text = RichText::new(format!("{k} = {shown}")).color(color);
                        if removed {
                            text = text.strikethrough();
                        }
                        ui.add(egui::Label::new(text).selectable(true));
                        if editable {
                            let label = if removed { "Keep" } else { "Remove" };
                            if ui.small_button(label).clicked() {
                                if removed {
                                    remove.retain(|r| r != k);
                                } else {
                                    remove.push(k.clone());
                                    put.remove(k);
                                }
                            }
                        }
                    });
                }
            }
            MergedOwned::Mixed => {
                ui.label(RichText::new("(differs between items: entries added or removed here change only those)").color(theme.muted));
            }
            _ => {}
        }
        // New entries, not yet applied.
        let existing: Vec<String> = match merged {
            MergedOwned::Same(PropValue::Map(m)) => m.keys().cloned().collect(),
            _ => Vec::new(),
        };
        for (k, v) in put.clone() {
            if existing.contains(&k) {
                continue;
            }
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{k} = {v}")).color(theme.accent));
                if ui.small_button("Remove").clicked() {
                    put.remove(&k);
                }
            });
        }
        if editable {
            let (mut k, mut v) = self.map_new.remove(&d.key).unwrap_or_default();
            let mut add = false;
            ui.horizontal(|ui| {
                small_field(ui, theme, self.text_id(&format!("#map-key-{}", d.key)), &mut k, 150.0, "Name", false);
                ui.label("=");
                let r = small_field(ui, theme, self.text_id(&format!("#map-value-{}", d.key)), &mut v, 200.0, "Value", false);
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                add = (find_dlg::plain_button(ui, theme, "Add").clicked() || enter) && !k.trim().is_empty();
            });
            if add {
                remove.retain(|r| r != k.trim());
                put.insert(k.trim().to_owned(), v.clone());
                k.clear();
                v.clear();
            }
            self.map_new.insert(d.key.clone(), (k, v));
        }
        if (put.clone(), remove.clone()) != before {
            let edit = (!put.is_empty() || !remove.is_empty()).then_some(Edit::Map { put, remove });
            self.sel.set_edit(&d.key, edit);
        }
        ui.add_space(8.0);
    }

    // ---------------------------------------------- confirm and running --

    fn running_view(&mut self, ui: &mut Ui, theme: &Theme, action: &mut Option<Action>) {
        match &mut self.stage {
            Stage::Confirm => {
                ui.label(RichText::new(format!("Change {}?", self.count_text())).size(14.5).strong().color(theme.text));
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(self.sel.summary()).color(theme.text)).wrap());
                ui.add_space(8.0);
                if self.recursive() {
                    ui.add(
                        egui::Label::new(
                            RichText::new("Everything inside the selected folders changes too. Links are changed themselves, never what they point to.")
                                .color(theme.text),
                        )
                        .wrap(),
                    );
                    ui.add_space(4.0);
                }
                for t in self.sel.confirm_texts() {
                    ui.add(egui::Label::new(RichText::new(t).color(theme.text)).wrap());
                    ui.add_space(4.0);
                }
                ui.add(egui::Label::new(RichText::new("This can't be undone.").color(theme.error)).wrap());
                if self.recursive() && !self.inside.is_some_and(|i| i.complete) {
                    ui.add_space(6.0);
                    ui.label(RichText::new("Counting what is inside…").color(theme.muted));
                }
            }
            Stage::Running | Stage::Stopping => {
                let (done, total, current) = &self.progress;
                let n = match total {
                    Some(t) => format!("{done} of {t}"),
                    None => done.to_string(),
                };
                ui.label(RichText::new(format!("Changing… {n} done")).color(theme.text));
                if let Some(c) = current {
                    ui.label(RichText::new(c).color(theme.muted));
                }
            }
            Stage::Asking(q) => {
                ui.add(egui::Label::new(RichText::new(&q.message).color(theme.text)).wrap());
                ui.add_space(8.0);
                if q.all_allowed {
                    find_dlg::checkbox(ui, theme, Id::unique(("xcmd-properties-all", q.q)), &mut q.for_all, "Do the same for the rest", Some('a'), true, None);
                    ui.add_space(6.0);
                }
                ui.horizontal(|ui| {
                    for c in &q.choices {
                        if find_dlg::plain_button(ui, theme, &c.label).clicked() {
                            *action = Some(Action::Answer { q: q.q, choice: c.key.clone(), all: q.for_all });
                        }
                    }
                });
            }
            Stage::Ended { changed, skipped, error } => {
                let mut s = format!("Changed {}", fmt::plural(*changed as usize, "item", "items"));
                if *skipped > 0 {
                    s.push_str(&format!(", skipped {}", fmt::plural(*skipped as usize, "item", "items")));
                }
                ui.label(RichText::new(s).color(theme.text));
                if let Some(e) = error {
                    ui.add_space(6.0);
                    ui.add(egui::Label::new(RichText::new(e.as_str()).color(theme.error)).wrap());
                }
            }
            Stage::Edit => {}
        }
    }

    fn status_line(&mut self, ui: &mut Ui, theme: &Theme, _action: &mut Option<Action>) {
        ui.add_space(8.0);
        let text = match self.stage {
            Stage::Edit if self.has_bad_fields() => {
                ui.label(RichText::new("A value in red can't be used as it is.").color(theme.error));
                return;
            }
            Stage::Edit => {
                let s = self.sel.summary();
                if s.is_empty() {
                    if self.can_set {
                        "Nothing changed yet".to_owned()
                    } else {
                        "These properties can't be changed here".to_owned()
                    }
                } else {
                    let n = self.count_text();
                    format!("Changes: {s} — {n}")
                }
            }
            _ => String::new(),
        };
        let mut job = egui::text::LayoutJob::single_section(text, egui::TextFormat::simple(FontId::proportional(13.0), theme.muted));
        job.wrap = egui::text::TextWrapping { max_rows: 2, ..egui::text::TextWrapping::truncate_at_width(ui.available_width()) };
        let g = ui.fonts_mut(|f| f.layout_job(job));
        ui.label(g);
    }
}

/// [`Merged`] with its value owned, so the selection can change while it
/// is used.
enum MergedOwned {
    Absent,
    Same(PropValue),
    Mixed,
}

trait MapSame {
    fn map_same(self, f: impl FnOnce(&PropValue) -> PropValue) -> MergedOwned;
}

impl MapSame for Merged<'_> {
    fn map_same(self, f: impl FnOnce(&PropValue) -> PropValue) -> MergedOwned {
        match self {
            Merged::Absent => MergedOwned::Absent,
            Merged::Same(v) => MergedOwned::Same(f(v)),
            Merged::Mixed => MergedOwned::Mixed,
        }
    }
}

/// A value as text, by the property's type.
pub fn value_text(d: &PropDecl, v: &PropValue) -> String {
    match (&d.kind, v) {
        (_, PropValue::Null) => "—".into(),
        (PropType::Size, v) => v.as_i64().map_or_else(String::new, |b| size_text(b.max(0) as u64)),
        (PropType::DateTime, v) => v.as_f64().map(props::format_local_time).unwrap_or_default(),
        (PropType::Flag, v) => if v.as_bool() == Some(true) { "Yes" } else { "No" }.into(),
        (PropType::Mode, v) => {
            let m = v.as_i64().unwrap_or(0) as u32 & 0o7777;
            format!("{} ({:o})", mode::text(m), m)
        }
        (PropType::Choice, PropValue::Text(t)) => d.choices.iter().find(|c| c.key == *t).map_or_else(|| t.clone(), |c| c.label.clone()),
        (_, PropValue::Principal { id, name: Some(n) }) => format!("{n} ({id})"),
        (_, PropValue::Principal { id, name: None }) => id.clone(),
        (_, PropValue::Map(m)) => m.iter().map(|(k, v)| format!("{k} = {v}")).collect::<Vec<_>>().join("\n"),
        (_, PropValue::Bool(b)) => if *b { "Yes" } else { "No" }.into(),
        (_, PropValue::Int(i)) => i.to_string(),
        (_, PropValue::Float(f)) => f.to_string(),
        (_, PropValue::Text(t)) => t.clone(),
    }
}

fn size_text(bytes: u64) -> String {
    if bytes < 1024 {
        fmt::size(bytes)
    } else {
        format!("{} ({} bytes)", fmt::size(bytes), group_digits(bytes))
    }
}

fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

pub fn items_text(files: usize, dirs: usize) -> String {
    match (files, dirs) {
        (f, 0) => fmt::plural(f, "file", "files"),
        (0, d) => fmt::plural(d, "folder", "folders"),
        (f, d) => format!("{}, {}", fmt::plural(f, "file", "files"), fmt::plural(d, "folder", "folders")),
    }
}

fn tab_label(group: &str) -> String {
    match group {
        "s3" => "S3".into(),
        g => {
            let mut c = g.chars();
            c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
        }
    }
}

/// The height of a small field (and of the buttons beside it).
const FIELD_H: f32 = 28.0;

/// The two parts of a date field: the date, and where it comes from.
const DATE_W: f32 = 176.0;
const SOURCE_W: f32 = 104.0;

/// The second part of a date field (`rect`): where the date comes from
/// (`shown`, empty for a typed date) and ▾, after a line; opens a menu (see
/// `egui::Popup::menu`), as a size field's unit does.
fn source_segment(ui: &mut Ui, theme: &Theme, id: Id, rect: Rect, shown: &str) -> egui::Response {
    let r = ui.interact(rect, id, Sense::CLICK.union(Sense::FOCUSABLE));
    let open = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&r));
    let p = ui.painter();
    p.vline(rect.left(), rect.top() + 6.0..=rect.bottom() - 6.0, Stroke::new(1.0_f32, theme.border));
    let inside = rect.shrink2(vec2(3.0, 3.0));
    if r.hovered() || open {
        p.rect_filled(inside, 4.0, theme.hover);
    }
    if r.has_focus() {
        p.rect_stroke(inside, 4.0, Stroke::new(1.5_f32, theme.accent), egui::StrokeKind::Inside);
    }
    let font = FontId::proportional(13.5);
    p.text(rect.left_center() + vec2(9.0, 0.0), egui::Align2::LEFT_CENTER, shown, font, theme.text);
    p.text(rect.right_center() - vec2(10.0, 0.0), egui::Align2::CENTER_CENTER, "▾", FontId::proportional(13.0), theme.muted);
    let label = if shown.is_empty() { "Date from".to_owned() } else { format!("Date from: {shown}") };
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, &label));
    r.on_hover_text("Now, or another of its dates")
}

/// A label and a value on one line (the value selectable, to copy).
fn row(ui: &mut Ui, theme: &Theme, label: &str, value: &str) {
    ui.horizontal_top(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(130.0, 20.0), Sense::hover());
        ui.painter().text(rect.left_center(), egui::Align2::LEFT_CENTER, label, FontId::proportional(13.0), theme.muted);
        ui.add(egui::Label::new(RichText::new(value).size(13.5).color(theme.text)).selectable(true).wrap());
    });
    ui.add_space(2.0);
}

/// The two parts of the mode field.
const MODE_SYM_W: f32 = 120.0;
const MODE_OCT_W: f32 = 64.0;

/// The width of the label column of a tab's rows (dates, permissions,
/// owner and group).
const LABEL_W: f32 = 96.0;

/// A row's label, in the label column.
fn row_label(ui: &mut Ui, theme: &Theme, label: &str) {
    let (rect, _) = ui.allocate_exact_size(vec2(LABEL_W - ui.spacing().item_spacing.x, FIELD_H), Sense::hover());
    let mut l = egui::text::LayoutJob::single_section(label.to_owned(), egui::TextFormat::simple(FontId::proportional(13.5), theme.text));
    l.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 4.0);
    let g = ui.fonts_mut(|f| f.layout_job(l));
    ui.painter().galley(pos2(rect.left(), rect.center().y - g.size().y / 2.0), g, theme.text);
}

fn label_above(ui: &mut Ui, theme: &Theme, label: &str) {
    ui.label(RichText::new(label).size(12.5).color(theme.muted));
    ui.add_space(2.0);
}

/// A field `width` wide (red border when `bad`).
fn small_field(ui: &mut Ui, theme: &Theme, id: Id, text: &mut String, width: f32, hint: &str, bad: bool) -> egui::Response {
    let edit = egui::TextEdit::singleline(text)
        .desired_width(width)
        .font(FontId::proportional(13.5))
        .hint_text(RichText::new(hint).color(theme.faint));
    let r = dialog::boxed_edit(ui, theme, id, dialog::FIELD, edit);
    if bad {
        ui.painter().rect_stroke(r.rect.expand2(vec2(9.0, 5.0)), 6.0, Stroke::new(1.5_f32, theme.error), egui::StrokeKind::Inside);
    }
    r
}

/// A checkbox that may be neither on nor off (`None`: the items differ),
/// drawn with a dash. A click is the caller's to act on.
fn tri_checkbox(ui: &mut Ui, theme: &Theme, id: Id, value: Option<bool>, label: &str, enabled: bool) -> egui::Response {
    let color = if enabled { theme.text } else { theme.disabled };
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), FontId::proportional(13.5), color));
    let w = if label.is_empty() { 15.0 } else { 15.0 + 8.0 + galley.size().x };
    let (rect, _) = ui.allocate_exact_size(vec2(w, 24.0), Sense::hover());
    let sense = if enabled { Sense::CLICK.union(Sense::FOCUSABLE) } else { Sense::hover() };
    let r = ui.interact(rect, id, sense);
    let p = ui.painter();
    let b = Rect::from_min_size(pos2(rect.left(), rect.center().y - 7.5), vec2(15.0, 15.0));
    let on = value != Some(false);
    let (fill, border) = match (on && enabled, r.hovered() && enabled) {
        (true, _) => (theme.strong_fill(theme.accent), theme.strong_fill(theme.accent)),
        (false, true) => (theme.panel, theme.accent),
        (false, false) => (theme.panel, theme.border),
    };
    let (fill, border) = if on && !enabled { (theme.disabled, theme.disabled) } else { (fill, border) };
    p.rect(b, 3.0, fill, Stroke::new(1.0_f32, border), egui::StrokeKind::Inside);
    let mark = theme.on_strong();
    match value {
        Some(true) => {
            let stroke = Stroke::new(1.8_f32, mark);
            p.line_segment([b.left_center() + vec2(3.0, 0.0), b.center_bottom() + vec2(-1.0, -3.5)], stroke);
            p.line_segment([b.center_bottom() + vec2(-1.0, -3.5), b.right_top() + vec2(-3.0, 3.5)], stroke);
        }
        None => {
            p.line_segment([b.left_center() + vec2(3.5, 0.0), b.right_center() + vec2(-3.5, 0.0)], Stroke::new(2.0_f32, mark));
        }
        Some(false) => {}
    }
    if r.has_focus() {
        p.rect_stroke(b.expand(2.5), 4.0, Stroke::new(1.5_f32, theme.accent), egui::StrokeKind::Outside);
    }
    if !label.is_empty() {
        p.galley(pos2(b.right() + 8.0, rect.center().y - galley.size().y / 2.0), galley, color);
    }
    let state = match value {
        Some(true) => "checked",
        Some(false) => "not checked",
        None => "mixed",
    };
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::CheckBox, enabled, format!("{label} {state}")));
    if value.is_none() {
        r.on_hover_text("Differs between the items; left like this, each keeps its own")
    } else {
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(decls: Vec<PropDecl>, values: &[(&str, &[(&str, PropValue)])]) -> Properties {
        let items = values.iter().map(|(n, _)| (n.to_string(), Kind::File)).collect();
        let mut p = Properties::new(Setup {
            id: 1,
            plugin: 0,
            dir: "/x".into(),
            sep: "/".into(),
            items,
            general: Vec::new(),
            file_bytes: 0,
            decls,
            can_read: true,
            can_set: true,
            can_principals: false,
            system: false,
            sizing: false,
        });
        for (n, vals) in values {
            p.sel.got(xcmd_protocol::PropItem { name: n.to_string(), values: vals.iter().map(|(k, v)| (k.to_string(), v.clone())).collect() });
        }
        p.loading = false;
        p
    }

    #[test]
    fn permission_boxes_cycle_through_mixed() {
        let decls = vec![PropDecl::new("mode", "Permissions", PropType::Mode, group::PERMISSIONS).recurse()];
        let p = win(decls, &[("a", &[("mode", PropValue::Int(0o644))]), ("b", &[("mode", PropValue::Int(0o744))])]);
        let x = mode::bit(0, 2);
        assert_eq!(p.bit_state(x, (0, 0)), None);
        let once = p.toggle_bit(x, (0, 0));
        assert_eq!(once, (x, 0));
        let twice = p.toggle_bit(x, once);
        assert_eq!(twice, (0, x));
        let thrice = p.toggle_bit(x, twice);
        assert_eq!(thrice, (0, 0), "back to each its own");
        // A bit all have: off, then back on (no edit).
        let r = mode::bit(0, 0);
        assert_eq!(p.toggle_bit(r, (0, 0)), (0, r));
        assert_eq!(p.toggle_bit(r, (0, r)), (0, 0));
    }

    #[test]
    fn the_two_parts_of_the_mode_follow_each_other() {
        let decls = vec![PropDecl::new("mode", "Permissions", PropType::Mode, group::PERMISSIONS)];
        let mut p = win(decls, &[("a", &[("mode", PropValue::Int(0o644))])]);
        assert_eq!(p.mode_parts(), ("rw-r--r--".to_owned(), "644".to_owned()));
        p.mode_typed("mode", "755".into(), "644", true);
        assert_eq!(p.sel.edit("mode"), Some(&Edit::ModeExact { files: 0o755, dirs: 0o755, x_only: false }));
        assert_eq!(p.mode_parts(), ("rwxr-xr-x".to_owned(), "755".to_owned()));
        p.typed.remove("mode-octal");
        p.mode_typed("mode", "u+x".into(), "rw-r--r--", false);
        assert_eq!(p.mode_parts(), ("rwxr--r--".to_owned(), "744".to_owned()));
        p.mode_typed("mode", "9".into(), "644", true);
        assert!(p.bad.contains("mode") && p.sel.edit("mode").is_none());
    }

    #[test]
    fn tabs_follow_the_declarations() {
        let decls = vec![
            PropDecl::new("owner", "Owner", PropType::Text, group::GENERAL),
            PropDecl::new("hidden", "Hidden", PropType::Flag, group::ATTRIBUTES).recurse(),
            PropDecl::new("modified", "Modified", PropType::DateTime, group::TIMES).edit(),
            PropDecl::new("tags", "Tags", PropType::Map, "s3").edit(),
        ];
        let p = win(decls, &[("a", &[("hidden", PropValue::Bool(true)), ("modified", PropValue::Int(5))])]);
        assert_eq!(p.tabs(), vec!["general", "attributes", "times"]);
        assert_eq!(tab_label("s3"), "S3");
        assert_eq!(p.first_tab_of(&[group::PERMISSIONS, group::ATTRIBUTES]).as_deref(), Some("attributes"));
        assert_eq!(group_digits(1_524_812_345), "1 524 812 345");
    }

}
