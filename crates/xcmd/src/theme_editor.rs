//! The theme editor: a window of its own for a theme file in the themes
//! folder. **Simple** works a theme out from an accent and a background
//! color (`theme::derive`); **All colors** offers every key. The app is
//! painted in the theme being edited while the editor is open, contrast
//! shortfalls are shown with a Fix, and saving writes only what differs from
//! the base theme.

use crate::autoscroll::Area as _;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, color_picker, vec2, Color32, Context, Key, Margin, Modifiers, RichText, Ui, UiBuilder, Vec2};

use crate::dialog::{self, DialogWindow, WindowEnv};
use crate::theme::{self, Theme, ThemeChoice, ThemeId, ThemeSource};

/// Size the window opens at, and the smallest it can be made.
pub const SIZE: Vec2 = Vec2::new(540.0, 560.0);
pub const MIN_SIZE: Vec2 = Vec2::new(420.0, 360.0);

/// The fields' height (as Find's) and the labels' column.
const FIELD_H: f32 = crate::find_dlg::FIELD_H;
const LABEL_W: f32 = 110.0;
/// A color field's width (its swatch and hex value).
const SWATCH_FIELD_W: f32 = 150.0;
/// All colors' labels are longer ("Selection, inactive panel").
const ALL_LABEL_W: f32 = 180.0;

/// The keys Simple works out (`theme::derive`).
const DERIVED: [&str; 8] = ["bg", "panel", "raised", "border", "accent", "selection", "selected_text", "border_active"];

/// Changes this close together are one step for Undo (dragging in a color
/// picker makes one change a frame).
const UNDO_PAUSE: Duration = Duration::from_millis(600);

#[derive(Clone, PartialEq)]
struct Snapshot {
    name: String,
    base: ThemeId,
    palette: Theme,
    accent: Color32,
    background: Color32,
    by_hand: BTreeSet<&'static str>,
}

/// What the editor asks of the app.
pub enum EditorAction {
    /// Paint the app in this theme while the editor is open.
    Preview(ThemeChoice),
    /// It was saved: read the themes folder again. `renamed`: the file's
    /// old path when the file was renamed after the theme. `first`: a new
    /// theme saved for the first time (its file made now): to be chosen.
    Saved { renamed: Option<PathBuf>, first: bool },
}

pub struct ThemeEditor {
    pub win: DialogWindow,
    pub e: Editor,
}

/// The editor's state (apart from its window, which draws it).
pub struct Editor {
    /// The theme file.
    pub path: PathBuf,
    now: Snapshot,
    simple: bool,
    /// The theme file as last saved (or read).
    saved: String,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    last_change: Option<Instant>,
    /// What was last sent to be previewed.
    previewed: Option<Theme>,
    /// A hex field being typed in: its key and text.
    typing: Option<(&'static str, String)>,
    /// Close was asked for with unsaved changes (asked again: discard).
    closing: bool,
    error: Option<String>,
    /// What a change of kind (a light base for a dark theme, say) did.
    kind_note: Option<String>,
    /// A new theme (New theme), its file not made yet: Save makes it, and
    /// is offered even with nothing changed; closing without saving leaves
    /// nothing behind.
    new: bool,
    /// A field of the window has the keyboard.
    pub has_focus: bool,
}

impl ThemeEditor {
    /// The editor of `choice`, a theme file; `new`: it was just made.
    pub fn new(win: DialogWindow, choice: &ThemeChoice, new: bool) -> Option<Self> {
        let ThemeSource::File(path) = &choice.source else { return None };
        let base = choice.base();
        let palette = choice.palette.clone();
        let (accent, background) = (palette.accent, palette.bg);
        // Set by hand (Simple leaves them): the keys Simple works out that
        // differ both from the base theme's and from what Simple makes.
        let derived = theme::derive(&palette, accent, background);
        let from = base.palette();
        let differs = |a: Option<Color32>, b: Option<Color32>| {
            a.zip(b).is_some_and(|(a, b)| a.a() != b.a() || theme::distance(a, b) > 0.01)
        };
        let by_hand = DERIVED
            .into_iter()
            .filter(|k| differs(palette.color(k), derived.color(k)) && differs(palette.color(k), from.color(k)))
            .collect();
        let now = Snapshot { name: choice.name.clone(), base, palette, accent, background, by_hand };
        // As saving would write it, to see changes.
        let saved = choice.to_toml(base);
        Some(ThemeEditor { win, e: Editor {
            path: path.clone(),
            now,
            simple: true,
            saved,
            undo: Vec::new(),
            redo: Vec::new(),
            last_change: None,
            previewed: None,
            typing: None,
            closing: false,
            error: None,
            kind_note: None,
            new,
            has_focus: false,
        } })
    }

    /// Shows the window for this frame. Returns what the app is to do, and
    /// whether it is to close.
    pub fn show(&mut self, ctx: &Context, env: &WindowEnv<'_>) -> (Vec<EditorAction>, bool) {
        let theme = env.theme;
        let mut actions = Vec::new();
        let mut close = false;
        let e = &mut self.e;
        let shown = self.win.show(ctx, env, |ui, own_window| {
            let size = if own_window { ui.available_size() } else { SIZE - vec2(32.0, 64.0) };
            let (full, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            ui.scope_builder(UiBuilder::new().max_rect(full), |ui| e.contents(ui, theme, own_window, &mut actions, &mut close));
            let ctx = ui.ctx().clone();
            e.has_focus = ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id)).is_some_and(|r| full.contains(r.rect.center()));
        });
        if shown.close_requested {
            close = self.e.close_asked();
        }
        if self.e.previewed.as_ref() != Some(&self.e.now.palette) {
            self.e.previewed = Some(self.e.now.palette.clone());
            actions.push(EditorAction::Preview(self.e.choice()));
        }
        (actions, close)
    }
}

impl Editor {

    fn choice(&self) -> ThemeChoice {
        ThemeChoice {
            source: ThemeSource::File(self.path.clone()),
            name: self.now.name.trim().to_owned(),
            palette: self.now.palette.clone(),
            base: Some(self.now.base),
        }
    }

    fn text(&self) -> String {
        self.choice().to_toml(self.now.base)
    }

    fn unsaved(&self) -> bool {
        self.text() != self.saved
    }

    /// Before a change: an undo step, unless the last change was just now.
    fn changing(&mut self, before: &Snapshot) {
        if self.last_change.is_none_or(|t| t.elapsed() > UNDO_PAUSE) {
            self.undo.push(before.clone());
            self.redo.clear();
        }
        self.last_change = Some(Instant::now());
        self.closing = false;
    }

    /// Simple's keys worked out again from the accent and background; keys
    /// set by hand are kept.
    fn rederive(&mut self) {
        let mut t = theme::derive(&self.now.palette, self.now.accent, self.now.background);
        for key in &self.now.by_hand {
            if let (Some(slot), Some(mine)) = (t.color_mut(key), self.now.palette.color(key)) {
                *slot = mine;
            }
        }
        self.now.palette = t;
    }

    /// A new base: the colors that differed from the old base stay. A base
    /// of the other kind makes the theme that kind: only the accent stays,
    /// the rest comes from the new base (and Simple works it out again).
    fn rebase(&mut self, base: ThemeId) {
        let (old, new) = (self.now.base.palette(), base.palette());
        if new.dark != old.dark {
            self.now.base = base;
            self.now.palette = new.clone();
            self.now.background = new.bg;
            self.now.by_hand.clear();
            self.rederive();
            let kind = if new.dark { "dark" } else { "light" };
            self.kind_note = Some(format!("Now a {kind} theme: its colors come from {}, but the accent stays. Ctrl+Z undoes it.", base.label()));
            return;
        }
        self.kind_note = None;
        let mut t = new.clone();
        for key in theme::COLOR_KEYS {
            if *key == "folder_edge" {
                if self.now.palette.folder_edge != old.folder_edge {
                    t.folder_edge = self.now.palette.folder_edge;
                }
                continue;
            }
            let mine = self.now.palette.color(key);
            if mine != old.color(key) {
                if let (Some(slot), Some(mine)) = (t.color_mut(key), mine) {
                    *slot = mine;
                }
            }
        }
        self.now.base = base;
        self.now.palette = t;
    }

    pub(crate) fn save(&mut self) -> Option<EditorAction> {
        if self.now.name.trim().is_empty() {
            self.error = Some("Give the theme a name.".into());
            return None;
        }
        // A new theme's file is made now, named after it, never over one
        // that is there.
        if self.new {
            if let Some(dir) = self.path.parent() {
                self.path = crate::themes_dir::free_path(dir, &self.now.name);
            }
        }
        let text = self.text();
        if let Err(e) = crate::themes_dir::write_atomic(&self.path, &text) {
            self.error = Some(format!("Could not save {}: {e}", self.path.display()));
            return None;
        }
        self.saved = text;
        self.error = None;
        self.closing = false;
        let first = std::mem::take(&mut self.new);
        let renamed = self.follow_name();
        Some(EditorAction::Saved { renamed, first })
    }

    /// The theme's file renamed after the theme, if the name changed.
    /// Returns the old path if it was renamed.
    fn follow_name(&mut self) -> Option<PathBuf> {
        let dir = self.path.parent()?.to_owned();
        let stem = self.path.file_stem()?.to_string_lossy().into_owned();
        let wanted = crate::themes_dir::file_stem(&self.now.name);
        // Already its name, or its name with a number a taken name got
        // ("Ocean 2"): kept, not renamed on every save.
        let numbered = stem
            .strip_prefix(wanted.as_str())
            .and_then(|rest| rest.strip_prefix(' '))
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        if stem == wanted || numbered {
            return None;
        }
        // Only the letter case: the same file on most systems, renamed as
        // it is. Else the first free name for it.
        let to = if stem.eq_ignore_ascii_case(&wanted) {
            dir.join(format!("{wanted}.toml"))
        } else {
            crate::themes_dir::free_path(&dir, &self.now.name)
        };
        match std::fs::rename(&self.path, &to) {
            Ok(()) => Some(std::mem::replace(&mut self.path, to)),
            Err(e) => {
                self.error = Some(format!("Saved, but could not rename the file to {}: {e}", to.display()));
                None
            }
        }
    }

    /// Close was asked for: closes unless there are unsaved changes and it
    /// is the first time.
    fn close_asked(&mut self) -> bool {
        if self.unsaved() && !self.closing {
            self.closing = true;
            return false;
        }
        true
    }

    fn contents(&mut self, ui: &mut Ui, theme: &Theme, own_window: bool, actions: &mut Vec<EditorAction>, close: &mut bool) {
        // Keys: save, undo, redo, close.
        let (save, undo, redo, escape) = ui.input_mut(|i| {
            (
                i.consume_key(Modifiers::COMMAND, Key::S),
                i.consume_key(Modifiers::COMMAND, Key::Z),
                i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z) || i.consume_key(Modifiers::COMMAND, Key::Y),
                i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if save {
            actions.extend(self.save());
        }
        if undo || redo {
            self.kind_note = None;
        }
        if undo {
            if let Some(s) = self.undo.pop() {
                self.redo.push(std::mem::replace(&mut self.now, s));
                self.last_change = None;
            }
        }
        if redo {
            if let Some(s) = self.redo.pop() {
                self.undo.push(std::mem::replace(&mut self.now, s));
                self.last_change = None;
            }
        }
        if escape && self.typing.is_none() {
            *close = self.close_asked();
        }

        let before = self.now.clone();
        // What to say above the buttons, if anything: room is kept for it,
        // so the buttons stay in the window.
        let note = if self.closing {
            Some("Unsaved changes: save them, or cancel again to discard them.".to_owned())
        } else {
            self.error.clone()
        };
        // The note is laid out first so its real height (one line or
        // several) is kept free, and the window doesn't grow to fit it.
        let note = note.map(|n| {
            let width = (ui.available_width() - 40.0).max(1.0);
            ui.fonts_mut(|f| f.layout(n, egui::FontId::proportional(12.5), theme.error, width))
        });
        let note_h = note.as_ref().map_or(0.0, |g| g.size().y + 12.0 + ui.spacing().item_spacing.y);
        let footer_h = 56.0 + note_h;
        let body = (ui.available_height() - footer_h).max(120.0);
        egui::ScrollArea::vertical().id_salt("xcmd-theme-editor").max_height(body).auto_shrink([false, false]).show_autoscroll(ui, |ui| {
            egui::Frame::NONE.inner_margin(Margin { left: 20, right: 20, top: 16, bottom: 12 }).show(ui, |ui| {
                ui.set_width(ui.available_width());
                self.header(ui, theme);
                ui.add_space(12.0);
                if self.simple {
                    self.simple_colors(ui, theme);
                } else {
                    self.all_colors(ui, theme);
                }
                ui.add_space(12.0);
                self.contrast(ui, theme);
            });
        });
        if self.now != before {
            self.changing(&before);
        }

        if let Some(note) = note {
            egui::Frame::NONE.inner_margin(Margin { left: 20, right: 20, top: 4, bottom: 8 }).show(ui, |ui| {
                ui.add(egui::Label::new(note));
            });
        }
        // Save (Create, for a new theme) saves and closes; Cancel closes
        // unsaved, asking once if anything changed. Ctrl+S saves and stays.
        let go = if self.new { "Create" } else { "Save" };
        let buttons = [dialog::Button::plain("Cancel"), dialog::Button::primary(go)];
        let r = dialog::footer(ui, theme, own_window, &buttons);
        if r[0].clicked() {
            *close = self.close_asked();
        }
        if r[1].clicked() {
            if let Some(saved) = self.save() {
                actions.push(saved);
                // Kept open when something went wrong (a rename), to say so.
                *close = self.error.is_none();
            }
        }
    }

    /// The theme's miniature beside its name and base; then Simple or All
    /// colors.
    fn header(&mut self, ui: &mut Ui, theme: &Theme) {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing = vec2(16.0, 0.0);
            // The theme as it is now, as Settings shows themes.
            let (rect, _) = ui.allocate_exact_size(vec2(168.0, 100.0), egui::Sense::hover());
            crate::settings_dlg::draw_mini(ui.painter(), rect, &self.now.palette);
            ui.painter().rect_stroke(rect, 6.0, egui::Stroke::new(1.0_f32, theme.border), egui::StrokeKind::Outside);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                dialog::caption(ui, theme, "Name");
                let name = dialog::boxed_edit(
                    ui,
                    theme,
                    ui.make_persistent_id("xcmd-theme-editor-name"),
                    dialog::FIELD,
                    egui::TextEdit::singleline(&mut self.now.name).desired_width(f32::INFINITY),
                );
                ui.ctx().accesskit_node_builder(name.id, |b| b.set_label("Name"));
                ui.add_space(10.0);
                dialog::caption(ui, theme, "Based on");
                // Every built-in theme, light ones first: the base makes the
                // theme light or dark.
                let labels: Vec<(ThemeId, String)> = ThemeId::ALL
                    .into_iter()
                    .filter(|id| !id.is_dark())
                    .chain(ThemeId::ALL.into_iter().filter(|id| id.is_dark()))
                    .map(|id| (id, format!("{} ({})", id.label(), id.kind().to_lowercase())))
                    .collect();
                let options: Vec<(ThemeId, &str)> = labels.iter().map(|(id, l)| (*id, l.as_str())).collect();
                let mut base = self.now.base;
                let width = ui.available_width();
                let r = crate::find_dlg::dropdown(ui, theme, ui.make_persistent_id("xcmd-theme-editor-base"), &mut base, &options, width);
                ui.ctx().accesskit_node_builder(r.id, |b| b.set_label("Based on"));
                if base != self.now.base {
                    let kind_changes = base.is_dark() != self.now.base.is_dark();
                    self.rebase(base);
                    if self.simple && !kind_changes {
                        self.rederive();
                    }
                }
                if let Some(note) = &self.kind_note {
                    ui.add_space(6.0);
                    ui.add(egui::Label::new(RichText::new(note).size(12.5).color(theme.muted)).wrap());
                }
            });
        });
        ui.add_space(18.0);
        if let Some(simple) = segmented(ui, theme, self.simple, ["Simple", "All colors"], 120.0) {
            self.simple = simple;
        }
    }

    /// Simple: an accent and a background; the rest worked out.
    fn simple_colors(&mut self, ui: &mut Ui, theme: &Theme) {
        ui.add_space(6.0);
        ui.label(RichText::new("The rest is worked out from these two.").size(12.5).color(theme.muted));
        ui.add_space(10.0);
        let (mut accent, mut background) = (self.now.accent, self.now.background);
        for (key, title, color) in [("simple-accent", "Accent", &mut accent), ("simple-background", "Background", &mut background)] {
            field_row(ui, theme, title, LABEL_W, |ui| self.swatch(ui, theme, key, color, false));
            ui.add_space(8.0);
        }
        if (accent, background) != (self.now.accent, self.now.background) {
            self.now.accent = accent;
            self.now.background = background;
            self.rederive();
        }
        let n = self.now.by_hand.len();
        if n > 0 {
            ui.horizontal(|ui| {
                let text = format!("{} set by hand in All colors.", crate::fmt::plural(n, "color", "colors"));
                ui.label(RichText::new(text).size(12.5).color(theme.muted));
                if ui.link("Reset them").clicked() {
                    self.now.by_hand.clear();
                    self.rederive();
                }
            });
        }
    }

    /// All colors, grouped: a swatch, its hex value and a reset to the base.
    fn all_colors(&mut self, ui: &mut Ui, theme: &Theme) {
        let base = self.now.base.palette();
        for (group, keys) in theme::COLOR_GROUPS {
            ui.add_space(14.0);
            ui.label(RichText::new(*group).size(12.0).strong().color(theme.muted));
            ui.add_space(6.0);
            for key in keys.iter().copied() {
                field_row(ui, theme, theme::color_label(key), ALL_LABEL_W, |ui| {
                    if key == "folder_edge" {
                        self.folder_edge(ui, theme, &base);
                        return;
                    }
                    let Some(mut color) = self.now.palette.color(key) else { return };
                    let translucent = matches!(key, "hover" | "selection_inactive" | "selection");
                    {
                        self.swatch(ui, theme, key, &mut color, translucent);
                        let from = base.color(key);
                        let changed = from.is_some_and(|f| f != color);
                        let id = ui.make_persistent_id(("xcmd-theme-reset", key));
                        let label = format!("Reset {} to {}'s", theme::color_label(key), self.now.base.label());
                        let tip = format!("Back to {}'s", self.now.base.label());
                        if dialog::reset_button(ui, theme, id, changed, &label, &tip) {
                            color = from.unwrap_or(color);
                        }
                    }
                    if Some(color) != self.now.palette.color(key) {
                        if let Some(slot) = self.now.palette.color_mut(key) {
                            *slot = color;
                        }
                        self.set_by_hand(key);
                    }
                });
                ui.add_space(6.0);
            }
        }
    }

    /// A key Simple works out was changed here: Simple leaves it from now on.
    fn set_by_hand(&mut self, key: &str) {
        if let Some(k) = DERIVED.iter().copied().find(|k| *k == key) {
            self.now.by_hand.insert(k);
        }
        if key == "accent" {
            self.now.accent = self.now.palette.accent;
        }
        if key == "bg" {
            self.now.background = self.now.palette.bg;
        }
    }

    /// The folder outline: on or off, and its color.
    fn folder_edge(&mut self, ui: &mut Ui, theme: &Theme, base: &Theme) {
        let mut edge = self.now.palette.folder_edge;
        // Its color in the fields' column ("None" in its place when off),
        // then a switch, as Settings' options have, to turn it on or off.
        let on = edge.is_some();
        match &mut edge {
            Some(color) => self.swatch(ui, theme, "folder_edge", color, false),
            None => {
                let (r, _) = ui.allocate_exact_size(vec2(SWATCH_FIELD_W, FIELD_H), egui::Sense::hover());
                let at = egui::pos2(r.left() + 10.0, r.center().y);
                ui.painter().text(at, egui::Align2::LEFT_CENTER, "None", egui::FontId::proportional(13.5), theme.muted);
            }
        }
        let r = crate::settings_dlg::switch(ui, theme, on, "Folder icon outline").on_hover_text("An outline around the folder icon");
        if r.clicked() {
            edge = (!on).then(|| base.folder_edge.unwrap_or(theme::with_lightness(self.now.palette.folder, 0.55)));
        }
        self.now.palette.folder_edge = edge;
    }

    /// A color as one field: its swatch (a click opens the color picker)
    /// and its hex value, typed into.
    fn swatch(&mut self, ui: &mut Ui, theme: &Theme, key: &'static str, color: &mut Color32, translucent: bool) {
        const W: f32 = SWATCH_FIELD_W;
        const SWATCH: f32 = 34.0;
        let (rect, _) = ui.allocate_exact_size(vec2(W, FIELD_H), egui::Sense::hover());
        let id = ui.make_persistent_id(("xcmd-theme-color", key));
        let name = theme::color_label(key);
        ui.painter().rect_filled(rect, 6.0, theme.panel);

        // The swatch: a click (or Enter) opens the picker under it.
        let sw = egui::Rect::from_min_size(rect.min, vec2(SWATCH, FIELD_H));
        let picker = ui.interact(sw, id.with("swatch"), egui::Sense::click());
        let alpha = if translucent { color_picker::Alpha::OnlyBlend } else { color_picker::Alpha::Opaque };
        egui::Popup::menu(&picker).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
            color_picker::color_picker_color32(ui, color, alpha);
        });
        if picker.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        ui.ctx().accesskit_node_builder(picker.id, |b| {
            b.set_role(egui::accesskit::Role::Button);
            b.set_label(format!("{name} color, {}", theme::hex(*color)));
            b.add_action(egui::accesskit::Action::Click);
        });

        // The hex value, in a child of its own (see `settings_dlg::stepper`).
        let mut text = match &self.typing {
            Some((k, t)) if *k == key => t.clone(),
            _ => theme::hex(*color),
        };
        let inner = egui::Rect::from_min_max(egui::pos2(sw.right() + 8.0, rect.top() + 4.0), egui::pos2(rect.right() - 8.0, rect.bottom() - 4.0));
        let mut field_ui = ui.new_child(UiBuilder::new().max_rect(inner).layout(egui::Layout::left_to_right(egui::Align::Center)));
        let field = field_ui.add(
            egui::TextEdit::singleline(&mut text)
                .id(id.with("hex"))
                .frame(egui::Frame::NONE)
                .margin(Margin::ZERO)
                .text_color(theme.text)
                .desired_width(inner.width())
                .align(egui::Align2::LEFT_CENTER),
        );
        ui.ctx().accesskit_node_builder(field.id, |b| b.set_label(format!("{name} hex value")));
        if field.changed() {
            let t = text.trim();
            let t = if t.starts_with('#') { t.to_owned() } else { format!("#{t}") };
            if matches!(t.len(), 7 | 9) {
                if let Ok(c) = Color32::from_hex(&t) {
                    *color = if translucent { c } else { Color32::from_rgb(c.r(), c.g(), c.b()) };
                }
            }
            self.typing = Some((key, text));
        }
        if field.lost_focus() && self.typing.as_ref().is_some_and(|(k, _)| *k == key) {
            self.typing = None;
        }

        // The swatch's color (on the panel, for a translucent one), the
        // line after it, the box's border.
        let p = ui.painter();
        let chip = sw.shrink(5.0);
        p.rect_filled(chip, 3.0, theme::over(*color, theme.panel));
        p.rect_stroke(chip, 3.0, egui::Stroke::new(1.0_f32, theme.border), egui::StrokeKind::Inside);
        p.vline(sw.right(), (rect.top() + 5.0)..=(rect.bottom() - 5.0), egui::Stroke::new(1.0_f32, theme.border));
        let focused = field.has_focus() || picker.has_focus();
        let edge = if focused { egui::Stroke::new(1.5_f32, theme.accent) } else { egui::Stroke::new(1.0_f32, theme.border) };
        p.rect_stroke(rect, 6.0, edge, egui::StrokeKind::Inside);
    }

    /// The contrast checks' shortfalls, if any: a notice listing them, each
    /// with a Fix, and Fix all.
    fn contrast(&mut self, ui: &mut Ui, theme: &Theme) {
        let shortfalls = theme::shortfalls(&self.now.palette);
        if shortfalls.is_empty() {
            return;
        }
        let colors: BTreeSet<&str> = shortfalls.iter().map(|s| s.fg).collect();
        let mut fix = None;
        let mut fix_all = false;
        ui.add_space(18.0);
        egui::Frame::NONE.fill(theme.hover).corner_radius(8).inner_margin(Margin::same(12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                // A warning, not an error: an amber triangle with "!"
                // (the theme's own amber, that of changes in compare mode).
                let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), egui::Sense::hover());
                let (top, left, right) = (egui::pos2(r.center().x, r.top() + 1.0), egui::pos2(r.left(), r.bottom() - 1.0), egui::pos2(r.right(), r.bottom() - 1.0));
                ui.painter().add(egui::Shape::convex_polygon(vec![top, right, left], theme.changed, egui::Stroke::new(1.5_f32, theme.changed)));
                let mark = egui::pos2(r.center().x, r.center().y + 2.0);
                ui.painter().text(mark, egui::Align2::CENTER_CENTER, "!", egui::FontId::proportional(11.0), theme.panel);
                let title = format!("{} hard to read", crate::fmt::plural(colors.len(), "color is", "colors are"));
                ui.label(RichText::new(title).size(13.5).strong().color(theme.text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Fix all").clicked() {
                        fix_all = true;
                    }
                });
            });
            ui.add_space(6.0);
            for (i, s) in shortfalls.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.add_space(24.0);
                    let text = format!(
                        "{} on {}: {:.1}:1, needs {}",
                        theme::color_label(s.fg),
                        theme::color_label(s.bg).to_lowercase(),
                        s.ratio,
                        s.needed
                    );
                    ui.label(RichText::new(text).size(12.5).color(theme.muted));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let r = ui.link("Fix");
                        ui.ctx().accesskit_node_builder(r.id, |b| {
                            b.set_label(format!("Fix {} on {}", theme::color_label(s.fg), theme::color_label(s.bg)))
                        });
                        if r.clicked() {
                            fix = Some(i);
                        }
                    });
                });
            }
        });
        if fix_all {
            // A fix can move a color that another check then looks at again.
            for _ in 0..4 {
                let left = theme::shortfalls(&self.now.palette);
                if left.is_empty() {
                    break;
                }
                for s in &left {
                    self.fix(s);
                }
            }
        } else if let Some(i) = fix {
            self.fix(&shortfalls[i]);
        }
    }

    /// `s`'s color made just light or dark enough (its hue kept).
    fn fix(&mut self, s: &theme::Shortfall) {
        let t = &mut self.now.palette;
        let under = match s.bg {
            "bg" => t.bg,
            "panel" => t.panel,
            _ => theme::over(t.selection, t.panel),
        };
        // A little over, so rounding doesn't leave it just short.
        let target = s.needed + 0.05;
        if s.fg == "folder" {
            match t.folder_edge {
                Some(edge) => t.folder_edge = Some(theme::fix_contrast(edge, under, target)),
                None => t.folder = theme::fix_contrast(t.folder, under, target),
            }
        } else if let Some(slot) = t.color_mut(s.fg) {
            *slot = theme::fix_contrast(*slot, under, target);
        }
        self.set_by_hand(s.fg);
    }
}

/// A row of a label and its field (`add`, laid out left to right from the
/// labels' column, `label_w` wide): the row is reserved first, so both are
/// centered on the same line.
fn field_row<R>(ui: &mut Ui, theme: &Theme, text: &str, label_w: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), FIELD_H), egui::Sense::hover());
    ui.painter().text(egui::pos2(row.left(), row.center().y), egui::Align2::LEFT_CENTER, text, egui::FontId::proportional(13.5), theme.text);
    let field = egui::Rect::from_min_max(egui::pos2(row.left() + label_w, row.top()), row.max);
    let mut child = ui.new_child(UiBuilder::new().max_rect(field).layout(egui::Layout::left_to_right(egui::Align::Center)));
    child.spacing_mut().item_spacing.x = 8.0;
    add(&mut child)
}

/// Two choices as one control, the first chosen when `first`, each `half`
/// wide. Returns the one clicked: true for the first.
pub(crate) fn segmented(ui: &mut Ui, theme: &Theme, first: bool, labels: [&str; 2], half: f32) -> Option<bool> {
    let (rect, _) = ui.allocate_exact_size(vec2(2.0 * half, 30.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 6.0, theme.panel);
    let mut out = None;
    for (k, text) in labels.into_iter().enumerate() {
        let r = egui::Rect::from_min_size(egui::pos2(rect.left() + k as f32 * half, rect.top()), vec2(half, rect.height()));
        let on = (k == 0) == first;
        let resp = ui.interact(r, ui.make_persistent_id(("xcmd-theme-editor-level", k)), egui::Sense::click());
        let p = ui.painter();
        if on {
            theme.fill(&p, r.shrink(3.0), 4.0, theme.selection);
        } else if resp.hovered() {
            p.rect_filled(r.shrink(3.0), 4.0, theme.hover);
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let (font, color) = if on {
            (egui::FontId::proportional(13.5), theme.selected_text)
        } else {
            (egui::FontId::proportional(13.5), theme.text)
        };
        p.text(r.center(), egui::Align2::CENTER_CENTER, text, font, color);
        if resp.has_focus() {
            p.rect_stroke(r.shrink(1.0), 5.0, egui::Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
        }
        ui.ctx().accesskit_node_builder(resp.id, |b| {
            b.set_role(egui::accesskit::Role::RadioButton);
            b.set_label(text);
            b.set_toggled(if on { egui::accesskit::Toggled::True } else { egui::accesskit::Toggled::False });
            b.add_action(egui::accesskit::Action::Click);
        });
        if resp.clicked() && !on {
            out = Some(k == 0);
        }
    }
    ui.painter().rect_stroke(rect, 6.0, egui::Stroke::new(1.0_f32, theme.border), egui::StrokeKind::Inside);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(dir: &std::path::Path, text: &str) -> ThemeEditor {
        let path = dir.join("ocean.toml");
        std::fs::write(&path, text).unwrap();
        let choice = ThemeChoice::load(&path).unwrap();
        let ctx = Context::default();
        ThemeEditor::new(DialogWindow::new(&ctx, 1, "Edit theme".into()), &choice, false).unwrap()
    }

    #[test]
    fn saving_writes_only_what_differs_from_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = editor(dir.path(), "name = 'Ocean'\ndark = true\nbase = 'forest'\n[colors]\naccent = '#4fc1e9'\n");
        assert!(!e.e.unsaved());
        assert_eq!(e.e.now.base, ThemeId::Forest);
        // Accent set by hand (it differs from what Simple makes of Forest's).
        e.e.now.accent = Color32::from_rgb(0xff, 0x88, 0x00);
        e.e.rederive();
        assert!(e.e.unsaved());
        e.e.save().unwrap();
        let text = std::fs::read_to_string(&e.e.path).unwrap();
        assert!(text.contains("base = \"forest\""), "{text}");
        assert!(!text.lines().any(|l| l.starts_with("text = ")), "unchanged keys are left out: {text}");
        let again = ThemeChoice::load(&e.e.path).unwrap();
        assert_eq!(again.palette.bg, e.e.now.palette.bg);
        assert_eq!(again.palette.selection, e.e.now.palette.selection);
        assert!(!e.e.unsaved());
    }

    #[test]
    fn a_new_base_keeps_what_was_changed() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = editor(dir.path(), "name = 'Ocean'\ndark = true\nbase = 'forest'\n[colors]\nerror = '#ff0000'\n");
        e.e.rebase(ThemeId::Graphite);
        assert_eq!(e.e.now.palette.error, Color32::from_rgb(0xff, 0, 0));
        assert_eq!(e.e.now.palette.bg, ThemeId::Graphite.palette().bg);
    }

    #[test]
    fn a_base_of_the_other_kind_changes_the_kind() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = editor(dir.path(), "name = 'Ocean'\ndark = true\nbase = 'forest'\n[colors]\naccent = '#4fc1e9'\nerror = '#ff0000'\n");
        let accent = e.e.now.accent;
        e.e.rebase(ThemeId::Daylight);
        assert!(!e.e.now.palette.dark);
        assert_eq!(e.e.now.base, ThemeId::Daylight);
        assert_eq!(e.e.now.accent, accent, "the accent stays");
        assert_eq!(e.e.now.palette.bg, ThemeId::Daylight.palette().bg);
        assert_eq!(e.e.now.palette.error, ThemeId::Daylight.palette().error, "the rest is the new base's");
        assert!(e.e.kind_note.is_some());
        e.e.save().unwrap();
        let again = ThemeChoice::load(&e.e.path).unwrap();
        assert!(!again.palette.dark, "saved as a light theme");
    }

    #[test]
    fn a_numbered_file_name_is_kept_on_save() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Ocean.toml"), "name = 'Ocean'\ndark = true\n").unwrap();
        let path = dir.path().join("Ocean 2.toml");
        std::fs::write(&path, "name = 'Ocean'\ndark = true\n").unwrap();
        let choice = ThemeChoice::load(&path).unwrap();
        let ctx = Context::default();
        let mut e = ThemeEditor::new(DialogWindow::new(&ctx, 1, "Edit theme".into()), &choice, false).unwrap();
        e.e.now.accent = Color32::from_rgb(0xff, 0x88, 0x00);
        e.e.save().unwrap();
        assert_eq!(e.e.path, path, "not renamed to Ocean 3");
    }

    #[test]
    fn a_new_theme_is_made_when_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Forest copy.toml");
        let choice = ThemeChoice {
            source: ThemeSource::File(path.clone()),
            name: "Forest copy".into(),
            palette: ThemeId::Forest.palette(),
            base: Some(ThemeId::Forest),
        };
        let ctx = Context::default();
        let mut e = ThemeEditor::new(DialogWindow::new(&ctx, 1, "New theme".into()), &choice, true).unwrap();
        assert!(e.e.close_asked(), "nothing changed: closes, nothing to keep");
        assert!(!path.exists());
        assert!(matches!(e.e.save(), Some(EditorAction::Saved { first: true, .. })));
        assert!(path.is_file());
        assert!(matches!(e.e.save(), Some(EditorAction::Saved { first: false, .. })));
    }

    #[test]
    fn closing_with_unsaved_changes_asks_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = editor(dir.path(), "name = 'Ocean'\ndark = true\n");
        assert!(e.e.close_asked(), "nothing to lose");
        e.e.now.name = "Deep ocean".into();
        assert!(!e.e.close_asked());
        assert!(e.e.close_asked(), "asked again: discarded");
    }
}
