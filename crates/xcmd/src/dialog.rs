//! What all dialog windows share: the window itself (an OS window of its
//! own, kept in front of the main window on Windows), and the pieces their
//! contents are made of, so every dialog looks and behaves the same:
//!
//! * a caption over each part,
//! * a box with the file or folder the dialog acts on, in full,
//! * a footer with the buttons on the right (in Tab order, left to right),
//!   and a focus ring on the button that has the keyboard.

use std::sync::Arc;

use eframe::egui::{
    self, pos2, vec2, Align, Color32, Context, IconData, Layout, Margin, Pos2, Response, RichText, CornerRadius,
    Sense, Stroke, Ui, Vec2, ViewportId, FontId, Id, text::{CCursor, CCursorRange},
};

use crate::owner;
use crate::panel::item_icon;
use crate::theme::Theme;

/// Width of dialog windows, in points.
pub const WIDTH: f32 = 460.0;
/// Inner margin of a dialog window (the footer reaches the edges).
pub const PAD: f32 = 18.0;
/// Size of a footer button (at least).
pub const BUTTON: Vec2 = Vec2::new(96.0, 30.0);
/// Room above and below the footer's buttons.
pub const FOOTER_PAD: f32 = 12.0;

/// The OS window a dialog lives in.
pub struct DialogWindow {
    pub title: String,
    pub viewport: ViewportId,
    /// Where it opened: centered over the main window, if known.
    pos: Option<Pos2>,
    /// Inner size in points; the height follows the contents.
    size: Vec2,
    /// On Windows: made an owned window of the main window yet.
    owned: bool,
    /// Drawn inside the main window, because the platform can't open
    /// another one (then it shares the main window's keyboard).
    pub embedded: bool,
    /// A window the user sizes (with this minimum size), filled edge to
    /// edge by its contents, instead of one that follows their height.
    resizable: Option<Vec2>,
    /// The zoom factor the window was last sized at (see `show`).
    zoom: f32,
    /// Ctrl+wheel movement in the window not yet turned into a zoom step.
    zoom_wheel: f32,
    /// A window of its own: in the taskbar, can be minimized and maximized,
    /// and not kept in front of the main window.
    standalone: bool,
    /// Frames drawn so far. A new window opens hidden and is shown once
    /// its first frame has been painted, so it never appears empty (white
    /// or black) for a moment, nor at a height that is still adjusting to
    /// its contents.
    frames: u32,
    /// A resizable window that grows to its contents (see `grow_to`): the
    /// frame it was last resized at, and whether the user has resized it
    /// since (then it is left as they made it).
    grows: Option<(u32, bool)>,
}

/// What showing a dialog window needs from the app.
pub struct WindowEnv<'a> {
    pub theme: &'a Theme,
    pub icon: &'a Arc<IconData>,
    /// The main window's native handle, to keep dialogs in front of it.
    pub main_window: Option<isize>,
}

pub struct Shown<R> {
    /// What the contents returned.
    pub inner: Option<R>,
    /// The window's own close button was clicked.
    pub close_requested: bool,
}

impl DialogWindow {
    /// A new window, centered over the upper part of the main window
    /// (`ctx` is the main window's). `n` makes it unique.
    pub fn new(ctx: &Context, n: u64, title: String) -> Self {
        let size = vec2(WIDTH, 236.0);
        let pos = ctx
            .input(|i| i.viewport().outer_rect)
            .map(|r| pos2(r.center().x - size.x / 2.0, r.top() + (r.height() * 0.22).min(180.0)));
        DialogWindow {
            title,
            viewport: ViewportId::from_hash_of(("xcmd-dialog", n)),
            pos,
            size,
            owned: false,
            embedded: false,
            resizable: None,
            zoom: ctx.zoom_factor(),
            zoom_wheel: 0.0,
            standalone: false,
            frames: 0,
            grows: None,
        }
    }

    /// A window the user can resize, opening at `size` (still centered),
    /// at least `min`. Its contents get the whole window, with no margin.
    pub fn resizable(mut self, size: Vec2, min: Vec2) -> Self {
        self = self.with_width(size.x);
        self.size = size;
        self.resizable = Some(min);
        self
    }

    /// A resizable window that grows to fit its contents, as reported to
    /// `grow_to` every frame, until the user resizes it.
    pub fn growing(mut self) -> Self {
        self.grows = Some((0, false));
        self
    }

    /// Makes the window `height` points tall inside (at most `max`, and
    /// the screen's), if it is shorter and the user hasn't resized it. It
    /// never shrinks, so it doesn't jump about when its contents change.
    pub fn grow_to(&mut self, ctx: &Context, height: f32, max: f32) {
        let Some((at, user)) = self.grows else { return };
        if self.embedded || user {
            return;
        }
        // Resized by the user: its size isn't the one asked for (allowing a
        // few frames for the window to follow a request).
        if self.frames > at + 3 {
            if let Some(inner) = self.inner_size(ctx) {
                if (inner - self.size).abs().max_elem() > 1.5 {
                    self.grows = Some((at, true));
                    return;
                }
            }
        }
        let screen = ctx.input(|i| i.viewport().monitor_size).map_or(max, |m| m.y * 0.9);
        let h = height.min(max).min(screen);
        if h <= self.size.y + 1.0 {
            return;
        }
        let grow = h - self.size.y;
        self.size.y = h;
        self.grows = Some((self.frames, false));
        ctx.send_viewport_cmd_to(self.viewport, egui::ViewportCommand::InnerSize(self.size));
        // Still centered where it opened, when it opens.
        if self.frames <= 2 {
            if let Some(pos) = &mut self.pos {
                pos.y -= grow / 2.0;
                ctx.send_viewport_cmd_to(self.viewport, egui::ViewportCommand::OuterPosition(*pos));
            }
        }
        ctx.request_repaint();
    }

    /// A window of its own (the viewer's), rather than a dialog.
    pub fn standalone(mut self) -> Self {
        self.standalone = true;
        self
    }

    /// A wider window (e.g. for more buttons), still centered.
    pub fn with_width(mut self, width: f32) -> Self {
        if let Some(pos) = &mut self.pos {
            pos.x -= (width - self.size.x) / 2.0;
        }
        self.size.x = width;
        self
    }

    /// The window's inner size in points, when it is a window of its own.
    pub fn inner_size(&self, ctx: &Context) -> Option<Vec2> {
        if self.embedded {
            return None;
        }
        ctx.input_for(self.viewport, |i| i.viewport().inner_rect).map(|r| r.size())
    }

    /// Brings the window to the front.
    pub fn focus(&self, ctx: &Context) {
        ctx.send_viewport_cmd_to(self.viewport, egui::ViewportCommand::Focus);
    }

    /// Shows the window for this frame; `contents(ui, own_window)` fills it.
    /// Call it every frame while the dialog is open; when it isn't called
    /// any more, the window closes.
    pub fn show<R>(&mut self, ctx: &Context, env: &WindowEnv<'_>, mut contents: impl FnMut(&mut Ui, bool) -> R) -> Shown<R> {
        let theme = env.theme;
        // Never larger than the screen (when zoomed in a lot). Applied when
        // the window opens and when a dialog is resized for a zoom change,
        // not to every frame: the screen's size in points shrinks as the zoom
        // grows, and the window would follow it.
        let screen = ctx.input(|i| i.viewport().monitor_size).map(|m| m * 0.95);
        let fit = |v: Vec2| screen.map_or(v, |m| v.min(m));
        if self.frames == 0 {
            self.size = fit(self.size);
            self.resizable = self.resizable.map(fit);
        }
        // Zoomed while open. A dialog is sized by the app for its contents,
        // so it scales with them: the same size in points, around its
        // center. A window the user arranges (the viewer) keeps its size, as
        // the main window does, and its contents adapt.
        let zoom = ctx.zoom_factor();
        if (zoom - self.zoom).abs() > 1e-4 {
            let ratio = self.zoom / zoom; // old points to new points
            self.zoom = zoom;
            if !self.embedded && !self.standalone {
                // As last reported, in the old zoom's points.
                let (outer, inner) = ctx.input_for(self.viewport, |i| (i.viewport().outer_rect, i.viewport().inner_rect));
                let size = fit(match (self.resizable, inner) {
                    (Some(_), Some(inner)) => inner.size(),
                    _ => self.size,
                });
                ctx.send_viewport_cmd_to(self.viewport, egui::ViewportCommand::InnerSize(size));
                if let Some(min) = self.resizable {
                    ctx.send_viewport_cmd_to(self.viewport, egui::ViewportCommand::MinInnerSize(fit(min)));
                }
                if let (Some(outer), Some(inner)) = (outer, inner) {
                    let center = outer.center().to_vec2() * ratio;
                    let chrome = (outer.size() - inner.size()) * ratio;
                    let pos = (center - (size + chrome) / 2.0).to_pos2();
                    ctx.send_viewport_cmd_to(self.viewport, egui::ViewportCommand::OuterPosition(pos));
                }
            }
        }
        // Hidden until a frame has been painted (see `frames`). A dialog
        // whose height follows its contents gets one more frame, the first
        // one measuring them.
        let hidden_frames = if self.resizable.is_some() && self.grows.is_none() { 1 } else { 2 };
        let visible = self.frames >= hidden_frames;
        if self.frames == hidden_frames && !self.embedded {
            // It was created hidden, so it didn't take the focus then.
            ctx.send_viewport_cmd_to(self.viewport, egui::ViewportCommand::Focus);
        }
        self.frames = self.frames.saturating_add(1);
        if !visible {
            ctx.request_repaint(); // on to the frame that shows it
        }
        let mut builder = egui::ViewportBuilder::default()
            .with_visible(visible)
            .with_title(self.title.clone())
            .with_icon(env.icon.clone())
            .with_inner_size(self.size)
            .with_resizable(self.resizable.is_some())
            .with_minimize_button(self.standalone)
            .with_maximize_button(self.standalone)
            .with_taskbar(self.standalone);
        if let Some(pos) = self.pos {
            builder = builder.with_position(pos);
        }
        if let Some(min) = self.resizable {
            builder = builder.with_min_inner_size(min);
        }
        let resizable = self.resizable.is_some();
        let mut zoom_wheel = self.zoom_wheel;
        let (shown, embedded, height) = ctx.show_viewport_immediate(self.viewport, builder, |ui, class| {
            if class == egui::ViewportClass::EmbeddedWindow {
                return (Shown { inner: Some(contents(ui, false)), close_requested: false }, true, 0.0);
            }
            let close_requested = ui.ctx().input(|i| i.viewport().close_requested());
            if resizable {
                let frame = egui::Frame::NONE.fill(theme.raised);
                let r = egui::CentralPanel::default().frame(frame).show(ui, |ui| contents(ui, true)).inner;
                crate::app::wheel_zoom(ui.ctx(), &mut zoom_wheel);
                return (Shown { inner: Some(r), close_requested }, false, 0.0);
            }
            let (r, height) = fill_window(ui, theme, |ui| contents(ui, true));
            crate::app::wheel_zoom(ui.ctx(), &mut zoom_wheel);
            (Shown { inner: Some(r), close_requested }, false, height)
        });
        self.embedded = embedded;
        self.zoom_wheel = zoom_wheel;
        // Grow or shrink to the contents (a long path, an error, a question).
        if !embedded && height > 0.0 && (height - self.size.y).abs() > 1.0 {
            self.size.y = height;
            ctx.request_repaint();
        }
        if !embedded && !self.owned && !self.standalone {
            self.owned = owner::set_owner(&self.title, env.main_window);
        }
        shown
    }
}

/// Fills a dialog's own window. Returns what `contents` returned and the
/// height the window needs, in points.
pub fn fill_window<R>(ui: &mut Ui, theme: &Theme, contents: impl FnOnce(&mut Ui) -> R) -> (R, f32) {
    let frame = egui::Frame::NONE.fill(theme.raised).inner_margin(Margin {
        left: 18,
        right: 18,
        top: 16,
        bottom: 0, // the footer has its own
    });
    let shown = egui::CentralPanel::default().frame(frame).show(ui, |ui| {
        let top = ui.max_rect().top();
        let r = contents(ui);
        // Where the contents end (the panel's own rect is the whole window).
        (r, ui.cursor().top() - top + PAD - 2.0)
    });
    shown.inner
}

/// The small label above a part of a dialog.
pub fn caption(ui: &mut Ui, theme: &Theme, text: &str) {
    ui.label(RichText::new(text).size(12.0).color(theme.muted));
    ui.add_space(5.0);
}

// ------------------------------------------------------- access keys --
//
// A dialog's fields and checkboxes each have a key of their own, the same
// in every language: Alt and it go to the field (or check the checkbox).
// While Alt is held (for a moment, with no other key: Alt+Tab doesn't
// flash them), each shows its key as a small keycap beside it, as the
// ribbon's key tips do. Tooltips show the keys they name as keycaps too.

/// How long Alt is held before the keys show.
const KEYS_AFTER: f64 = 0.3;

/// Whether the keys' badges show in this window now: Alt held for a
/// moment, with no other key pressed since.
pub fn keys_shown(ctx: &Context) -> bool {
    let id = Id::unique(("xcmd-alt-held", ctx.viewport_id()));
    let (alt, now, other) = ctx.input(|i| {
        // (Alt itself comes as a key too, AltLeft or AltRight, again and
        // again while it is held: not another key.)
        let other = i.events.iter().any(|e| match e {
            egui::Event::Key { key, pressed: true, .. } => !format!("{key:?}").starts_with("Alt"),
            egui::Event::Text(_) => true,
            _ => false,
        }) || i.pointer.any_down();
        (i.modifiers.alt && !i.modifiers.command, i.time, other)
    });
    if !alt {
        ctx.data_mut(|d| d.remove::<(f64, bool)>(id));
        return false;
    }
    let (since, spoiled) = ctx.data_mut(|d| *d.get_temp_mut_or_insert_with(id, || (now, false)));
    let spoiled = spoiled || other;
    ctx.data_mut(|d| d.insert_temp(id, (since, spoiled)));
    if spoiled {
        return false;
    }
    let waited = now - since;
    if waited < KEYS_AFTER {
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(KEYS_AFTER - waited));
        return false;
    }
    true
}

/// A keycap: `text` (a key, `Alt`, `C`) in a small raised box whose
/// left edge is at `left`, centered on `y`. Returns where it is.
pub fn keycap(p: &egui::Painter, theme: &Theme, left: f32, y: f32, text: &str) -> egui::Rect {
    let galley = p.layout_no_wrap(text.to_owned(), FontId::proportional(11.0), theme.text);
    let w = (galley.size().x + 8.0).max(16.0);
    let rect = egui::Rect::from_min_size(pos2(left, y - 8.0), vec2(w, 16.0));
    p.rect(rect, 3.0, theme.raised, Stroke::new(1.0_f32, theme.border), egui::StrokeKind::Inside);
    p.line_segment([rect.left_bottom() + vec2(2.0, -0.5), rect.right_bottom() + vec2(-2.0, -0.5)], Stroke::new(1.0_f32, theme.border));
    p.galley(pos2(rect.center().x - galley.size().x / 2.0, rect.center().y - galley.size().y / 2.0), galley, theme.text);
    rect
}

/// While the keys show (see [`keys_shown`]): `key`'s keycap at `left`,
/// centered on `y`, over everything else in the window. For a screen
/// reader, widget `id` (if any) says it has the shortcut Alt and `key`.
pub fn key_badge(ui: &Ui, theme: &Theme, left: f32, y: f32, key: char, id: Option<Id>) {
    if let Some(id) = id {
        ui.ctx().accesskit_node_builder(id, |b| b.set_keyboard_shortcut(format!("Alt+{}", key.to_ascii_uppercase())));
    }
    if !keys_shown(ui.ctx()) {
        return;
    }
    let p = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, Id::unique("xcmd-key-badges")));
    keycap(&p, theme, left, y, &key.to_ascii_uppercase().to_string());
}

/// A [`caption`] with its field's key `key` (Alt and it go to the field),
/// shown after the caption while Alt is held.
pub fn keyed_caption(ui: &mut Ui, theme: &Theme, text: &str, key: char) {
    let r = ui.label(RichText::new(text).size(12.0).color(theme.muted));
    key_badge(ui, theme, r.rect.right() + 6.0, r.rect.center().y, key, None);
    ui.add_space(5.0);
}

/// Alt and `key` were pressed: taken, with the character they may type
/// too (as Option and a letter do on a Mac). `ours`: the dialog's own
/// window, or it has the keyboard (drawn inside the main window).
pub fn alt_key(ui: &Ui, key: char, ours: bool) -> bool {
    if !ours || !key.is_ascii_alphabetic() {
        return false;
    }
    let Some(k) = egui::Key::from_name(&key.to_ascii_uppercase().to_string()) else { return false };
    let hit = ui.input_mut(|i| i.consume_key(egui::Modifiers::ALT, k));
    if hit {
        ui.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Text(t) if t.chars().count() == 1)));
    }
    hit
}

/// A key for each of `labels` (a plugin's fields, whose names we don't
/// know): the first letter of a word in it, else any letter in it, that
/// `taken` and the labels before haven't. One with no letter left gets
/// none.
pub fn pick_keys(labels: &[&str], taken: &[char]) -> Vec<Option<char>> {
    let mut used: Vec<char> = taken.iter().map(|c| c.to_ascii_lowercase()).collect();
    labels
        .iter()
        .map(|label| {
            let chars: Vec<char> = label.chars().collect();
            let initial = |i: usize| i == 0 || !chars[i - 1].is_alphanumeric();
            let free = |i: usize| chars[i].is_ascii_alphabetic() && !used.contains(&chars[i].to_ascii_lowercase());
            let pick = (0..chars.len()).filter(|&i| initial(i)).chain(0..chars.len()).find(|&i| free(i));
            let key = pick.map(|i| chars[i].to_ascii_lowercase());
            used.extend(key);
            key
        })
        .collect()
}

/// A tooltip `tip` whose keys, in brackets at its end (`Match case
/// (Alt+C)`, `The next match (Enter, F3)`), show as keycaps.
pub fn on_hover_keys(r: Response, theme: &Theme, tip: &str) -> Response {
    let Some((text, keys)) = tip.strip_suffix(')').and_then(|t| t.rsplit_once(" (")) else {
        return r.on_hover_text(tip);
    };
    let (text, keys) = (text.to_owned(), keys.to_owned());
    r.on_hover_ui(|ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(&text);
            ui.add_space(6.0);
            for (n, combo) in keys.split(", ").enumerate() {
                if n > 0 {
                    ui.label(RichText::new("or").color(theme.muted));
                }
                for (k, key) in combo.split('+').enumerate() {
                    if k > 0 {
                        ui.label(RichText::new("+").color(theme.muted));
                    }
                    let galley = ui.painter().layout_no_wrap(key.to_owned(), FontId::proportional(11.0), theme.text);
                    let (rect, _) = ui.allocate_exact_size(vec2((galley.size().x + 8.0).max(16.0), 16.0), Sense::hover());
                    keycap(ui.painter(), theme, rect.left(), rect.center().y, key);
                }
            }
        });
    })
}

/// A dialog's heading: what it is about to do, or doing.
pub fn heading(ui: &mut Ui, theme: &Theme, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).size(15.0).strong().color(theme.text)).wrap());
    ui.add_space(10.0);
}

/// A padded, full-width input with the same focus border in every dialog.
pub fn text_field(
    ui: &mut Ui,
    theme: &Theme,
    id: Id,
    text: &mut String,
    select: &mut Option<(usize, usize)>,
    secret: bool,
) -> Response {
    let ctx = ui.ctx().clone();
    let focused = ctx.memory(|m| m.has_focus(id));
    field_box(ui, theme, focused, |ui| {
            let out = egui::TextEdit::singleline(text)
                .id(id)
                .font(FontId::proportional(14.0))
                .text_color(theme.text)
                .frame(egui::Frame::NONE)
                .desired_width(f32::INFINITY)
                .password(secret)
                .show(ui);
            if let Some((a, b)) = select.take() {
                let mut state = out.state;
                state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(a), CCursor::new(b))));
                state.store(&ctx, out.response.id);
                ctx.request_repaint();
            }
            out.response.response
        })
}

/// A text field's box, as the dialogs draw it: filled, with a border that
/// is the accent's (and thicker) while it has the keyboard. The border is
/// painted over the box, not counted in its size, so the keyboard going
/// from field to field never moves anything.
pub fn field_box<R>(ui: &mut Ui, theme: &Theme, focused: bool, add: impl FnOnce(&mut Ui) -> R) -> R {
    // The margin inside, and room for a 1-point border (as the box had).
    field_box_with(ui, theme, focused, Margin::symmetric(10, 8), add)
}

/// [`field_box`] with another margin inside (a small field beside buttons).
pub fn field_box_with<R>(ui: &mut Ui, theme: &Theme, focused: bool, margin: Margin, add: impl FnOnce(&mut Ui) -> R) -> R {
    let shown = egui::Frame::NONE.fill(theme.panel).corner_radius(6).inner_margin(margin).show(ui, add);
    let stroke = if focused { Stroke::new(1.5_f32, theme.accent) } else { Stroke::new(1.0_f32, theme.border) };
    ui.painter().rect_stroke(shown.response.rect, 6.0, stroke, egui::StrokeKind::Inside);
    shown.inner
}

/// `edit` as the dialogs' fields are: in a [`field_box`] (with `margin`
/// inside), its own frame and margin dropped, in the theme's text color.
pub fn boxed_edit(ui: &mut Ui, theme: &Theme, id: Id, margin: Margin, edit: egui::TextEdit<'_>) -> Response {
    let focused = ui.ctx().memory(|m| m.has_focus(id));
    field_box_with(ui, theme, focused, margin, |ui| {
        ui.add(edit.id(id).frame(egui::Frame::NONE).margin(Margin::ZERO).text_color(theme.text))
    })
}

/// The margin inside a field, so it is as tall as Find's fields (28).
pub const FIELD: Margin = Margin::symmetric(9, 5);

/// The file or folder a dialog acts on, in full: an inset box with its
/// icon and path (wrapped, selectable so it can be copied).
pub fn context_box(ui: &mut Ui, theme: &Theme, path: &str, is_dir: bool) {
    context_frame(ui, theme, path, Some(ContextIcon::Item(is_dir)));
}

/// The same for what a dialog acts on that is no file or folder: the text
/// alone, with no icon.
pub fn context_text_box(ui: &mut Ui, theme: &Theme, text: &str) {
    context_frame(ui, theme, text, None);
}

/// The same for a plugin: its name after its icon, as the drive menu
/// shows it.
pub fn context_plugin_box(ui: &mut Ui, theme: &Theme, name: &str, icon: crate::tabs::RootIcon) {
    context_frame(ui, theme, name, Some(ContextIcon::Root(icon)));
}

/// A context box's icon: of an item (a folder if true), or of a plugin.
#[derive(Clone, Copy)]
enum ContextIcon {
    Item(bool),
    Root(crate::tabs::RootIcon),
}

/// Space between the icon and the path in a context box.
const ICON_GAP: f32 = 8.0;

/// `text` in the context box, after `icon` if any (an item's is that of an
/// item named `text`).
///
/// The text can be selected (and copied) as in a read-only field: the
/// whole box takes the pointer, with the text cursor anywhere in it, and a
/// drag from beside the text selects from its nearest character.
fn context_frame(ui: &mut Ui, theme: &Theme, text: &str, icon: Option<ContextIcon>) {
    let mut laid_out = None;
    let frame = egui::Frame::NONE
        .fill(theme.panel)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(6)
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                // The gap after the icon is the box's own, whatever spacing
                // the caller uses around it.
                ui.spacing_mut().item_spacing.x = ICON_GAP;
                if let Some(icon) = icon {
                    let (rect, _) = ui.allocate_exact_size(vec2(16.0, 18.0), Sense::hover());
                    match icon {
                        ContextIcon::Item(is_dir) => item_icon(ui.painter(), rect.center(), theme, text, is_dir),
                        ContextIcon::Root(root) => crate::tabs::root_icon(ui.painter(), rect.center(), theme.file_icon, root),
                    }
                }
                // Room for the text, wrapped; drawn over the box below.
                let job = egui::text::LayoutJob::simple(text.to_owned(), FontId::proportional(13.5), theme.text, ui.available_width());
                let galley = ui.fonts_mut(|f| f.layout_job(job));
                let (rect, _) = ui.allocate_exact_size(galley.size(), Sense::hover());
                laid_out = Some((rect.left_top(), galley));
            });
        });
    let Some((at, galley)) = laid_out else { return };
    // As a selectable label does, but over the whole box: dragging selects,
    // and Tab doesn't stop here.
    let mut sense = if ui.input(|i| i.has_touch_screen()) { Sense::click() } else { Sense::click_and_drag() };
    sense -= Sense::FOCUSABLE;
    let response = ui.interact(frame.response.rect, frame.response.id.with("text"), sense);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
    egui::text_selection::LabelSelectionState::label_text_selection(ui, &response, at, galley, theme.text, Stroke::NONE);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    /// Outlined: Cancel, Skip…
    Plain,
    /// Filled with the accent color: the expected action.
    Primary,
    /// Filled red: an action that can't be undone.
    Danger,
}

pub struct Button<'a> {
    pub label: &'a str,
    pub kind: ButtonKind,
    pub enabled: bool,
    /// At the footer's left end, apart from the others (Apply, say).
    pub left: bool,
}

impl<'a> Button<'a> {
    pub fn plain(label: &'a str) -> Self {
        Button { label, kind: ButtonKind::Plain, enabled: true, left: false }
    }
    pub fn primary(label: &'a str) -> Self {
        Button { label, kind: ButtonKind::Primary, enabled: true, left: false }
    }
    pub fn danger(label: &'a str) -> Self {
        Button { label, kind: ButtonKind::Danger, enabled: true, left: false }
    }
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    /// At the left end of the footer, set apart from the buttons that end
    /// the dialog.
    pub fn left(mut self) -> Self {
        self.left = true;
        self
    }
}

/// The footer: a band across the whole window (when it is a window of its
/// own) with the buttons on the right, created left to right so Tab moves
/// through them in the order they are seen. Returns their responses.
pub fn footer(ui: &mut Ui, theme: &Theme, own_window: bool, buttons: &[Button<'_>]) -> Vec<Response> {
    let top = ui.cursor().top();
    let band_h = BUTTON.y + 2.0 * FOOTER_PAD;
    if own_window {
        let screen = ui.ctx().viewport_rect();
        let band = egui::Rect::from_min_max(pos2(screen.left(), top), pos2(screen.right(), top + band_h));
        ui.painter().rect_filled(band, CornerRadius::ZERO, band_fill(theme));
        ui.painter().hline(band.x_range(), top, Stroke::new(1.0_f32, theme.border));
    } else {
        ui.painter().hline(ui.max_rect().x_range(), top, Stroke::new(1.0_f32, theme.border));
    }
    ui.add_space(FOOTER_PAD);
    // Widths first, to right-align the row.
    let font = egui::TextStyle::Button.resolve(ui.style());
    let gap = 8.0;
    let gaps = gap * buttons.len().saturating_sub(1) as f32;
    let text: Vec<f32> = buttons
        .iter()
        .map(|b| ui.fonts_mut(|f| f.layout_no_wrap(b.label.to_owned(), font.clone(), Color32::WHITE).size().x) + 28.0)
        .collect();
    // The usual width, unless that doesn't fit (many buttons): just the text's.
    let mut widths: Vec<f32> = text.iter().map(|w| w.max(BUTTON.x)).collect();
    if widths.iter().sum::<f32>() + gaps > ui.available_width() {
        widths = text.iter().map(|w| w.max(64.0)).collect();
    }
    let mut out = Vec::with_capacity(buttons.len());
    let row = vec2(ui.available_width(), BUTTON.y);
    ui.allocate_ui_with_layout(row, Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = gap;
        // Left buttons first, then the rest at the right end; the
        // responses in the order the buttons were given.
        let left = buttons.iter().take_while(|b| b.left).count();
        let rest: f32 = widths[left..].iter().sum::<f32>() + gap * buttons.len().saturating_sub(left + 1) as f32;
        for (i, (b, w)) in buttons.iter().zip(widths).enumerate() {
            if i == left {
                ui.add_space((ui.available_width() - rest - gap).max(0.0));
            }
            // Readable text on each fill (see `Theme::on_strong`).
            let on_fill = theme.on_strong();
            let state = if b.enabled { pointer_state(ui, ui.next_auto_id()) } else { PointerState::None };
            let widget = match b.kind {
                ButtonKind::Plain => egui::Button::new(RichText::new(b.label).color(theme.text))
                    .fill(plain_fill(theme, state))
                    .stroke(plain_stroke(theme, state)),
                ButtonKind::Primary => egui::Button::new(RichText::new(b.label).color(on_fill).strong())
                    .fill(filled(theme, theme.strong_fill(theme.accent), state))
                    .stroke(strong_stroke(theme, state)),
                ButtonKind::Danger => egui::Button::new(RichText::new(b.label).color(on_fill).strong())
                    .fill(filled(theme, theme.strong_fill(theme.error), state))
                    .stroke(strong_stroke(theme, state)),
            };
            let r = ui.add_enabled(b.enabled, widget.corner_radius(6).min_size(vec2(w, BUTTON.y)));
            focus_ring(ui, &r, theme);
            out.push(r);
        }
    });
    ui.add_space(FOOTER_PAD);
    out
}

/// The color of a dialog's bands around its page: the footer with its
/// buttons, and the tabs (Properties).
pub fn band_fill(theme: &Theme) -> Color32 {
    if theme.dark || theme.high_contrast.is_some() {
        theme.panel
    } else {
        Color32::from_rgb(0xf4, 0xf6, 0xf9)
    }
}

/// Where the mouse pointer is with respect to a button.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PointerState {
    None,
    Hovered,
    Pressed,
}

/// The pointer's state on the widget `id` will get (`ui.next_auto_id()`
/// just before adding it), as of the last frame: buttons given a fill of
/// their own get no hover or press look from egui, so they ask this first.
/// (A frame late, which doesn't show.)
pub fn pointer_state(ui: &Ui, id: egui::Id) -> PointerState {
    match ui.ctx().read_response(id) {
        Some(r) if r.is_pointer_button_down_on() => PointerState::Pressed,
        Some(r) if r.hovered() => PointerState::Hovered,
        _ => PointerState::None,
    }
}

/// A colored fill (Primary, Danger) under the pointer: a step away from
/// the background (lighter on the dark theme, darker on the light one),
/// which only raises the contrast of the text on it. Under High Contrast
/// it stays as it is (`strong_stroke` shows the pointer instead).
pub fn filled(theme: &Theme, fill: Color32, state: PointerState) -> Color32 {
    if theme.high_contrast.is_some() {
        return fill;
    }
    let toward = if theme.dark { Color32::WHITE } else { Color32::BLACK };
    match state {
        PointerState::None => fill,
        PointerState::Hovered => fill.lerp_to_gamma(toward, 0.12),
        PointerState::Pressed => fill.lerp_to_gamma(toward, 0.24),
    }
}

/// A plain (outlined) button, as the dialogs' Cancel is, `height` tall,
/// for use outside a footer (Settings' New… and Rename…, say). Disabled
/// (dimmed) unless `enabled`.
pub fn plain_button(ui: &mut Ui, theme: &Theme, label: &str, enabled: bool, height: f32) -> Response {
    let state = if enabled { pointer_state(ui, ui.next_auto_id()) } else { PointerState::None };
    let color = if enabled { theme.text } else { theme.disabled };
    let button = egui::Button::new(RichText::new(label).color(color))
        .fill(plain_fill(theme, state))
        .stroke(plain_stroke(theme, state))
        .corner_radius(6)
        .min_size(vec2(64.0, height));
    let r = ui.add_enabled(enabled, button);
    focus_ring(ui, &r, theme);
    r
}

/// A plain (outlined) button's fill under the pointer: none under High
/// Contrast, where `plain_stroke` shows it.
pub fn plain_fill(theme: &Theme, state: PointerState) -> Color32 {
    match state {
        _ if theme.high_contrast.is_some() => Color32::TRANSPARENT,
        PointerState::None => Color32::TRANSPARENT,
        PointerState::Hovered => theme.hover,
        PointerState::Pressed => theme.hover.lerp_to_gamma(theme.text, 0.12),
    }
}

/// A plain button's outline: the border, or under High Contrast the link
/// color under the pointer and the highlight while pressed.
pub fn plain_stroke(theme: &Theme, state: PointerState) -> Stroke {
    match (theme.high_contrast, state) {
        (Some(c), PointerState::Hovered) => Stroke::new(2.0_f32, c.hot_light),
        (Some(c), PointerState::Pressed) => Stroke::new(2.0_f32, c.highlight),
        _ => Stroke::new(1.0_f32, theme.border),
    }
}

/// A filled button's outline: none, or under High Contrast (where its fill
/// doesn't change) the link color under the pointer, the text when pressed.
pub fn strong_stroke(theme: &Theme, state: PointerState) -> Stroke {
    match (theme.high_contrast, state) {
        (Some(c), PointerState::Hovered) => Stroke::new(2.0_f32, c.hot_light),
        (Some(c), PointerState::Pressed) => Stroke::new(2.0_f32, c.window_text),
        _ => Stroke::NONE,
    }
}

/// A setting's reset: a borderless ↺, 22 points square, `label` for screen
/// readers and `tip` (what it goes back to) on hover. When not `shown` (the
/// setting is as it was), its room is kept, so nothing beside it moves.
/// True when clicked.
pub fn reset_button(ui: &mut Ui, theme: &Theme, id: Id, shown: bool, label: &str, tip: &str) -> bool {
    let (rect, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
    if !shown {
        return false;
    }
    let resp = ui.interact(rect, id, Sense::click()).on_hover_text(tip);
    let hot = resp.hovered();
    let p = ui.painter();
    if hot {
        p.rect_filled(rect, 5.0, theme.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let ink = Stroke::new(1.5_f32, if hot { theme.text } else { theme.muted });
    // An open circle from the top right, clockwise to the top left, its
    // arrowhead at the start, pointing back (↺).
    let (c, r) = (rect.center(), 5.5);
    let at = |deg: f32| {
        let a = deg.to_radians();
        c + vec2(a.cos(), a.sin()) * r
    };
    let arc: Vec<Pos2> = (0..=24).map(|i| at(-60.0 + i as f32 * 12.5)).collect();
    p.add(egui::Shape::line(arc, ink));
    let a = (-60.0_f32).to_radians();
    let (radial, back) = (vec2(a.cos(), a.sin()), vec2(a.sin(), -a.cos()));
    let tip_at = at(-60.0) + back * 3.0;
    p.add(egui::Shape::convex_polygon(
        vec![tip_at, at(-60.0) + radial * 3.0 - back * 1.0, at(-60.0) - radial * 3.0 - back * 1.0],
        ink.color,
        Stroke::NONE,
    ));
    focus_ring(ui, &resp, theme);
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(egui::accesskit::Role::Button);
        b.set_label(label);
        b.add_action(egui::accesskit::Action::Click);
    });
    resp.clicked()
}

/// A keyboard focus indicator around a button (3:1 against the background).
pub fn focus_ring(ui: &Ui, r: &Response, theme: &Theme) {
    if r.has_focus() {
        // Wider in a more-contrast variant.
        let width = if theme.more_contrast { 3.0_f32 } else { 2.0 };
        ui.painter().rect_stroke(r.rect.expand(2.5), 8.0, Stroke::new(width, theme.accent), egui::StrokeKind::Middle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_picked_from_labels() {
        let keys = pick_keys(&["Hostname", "Port", "Password", "Private key", "x", "x"], &['h']);
        assert_eq!(keys, [Some('o'), Some('p'), Some('a'), Some('k'), Some('x'), None], "initials first, then any letter not taken");
    }

    #[test]
    fn zip_context_uses_archive_icon_but_zip_folders_do_not() {
        let theme = Theme::dark();
        for (is_dir, expected) in [(false, true), (true, false)] {
            let ctx = Context::default();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 200.0))),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                context_box(ui, &theme, r"C:\folder\archive.ZIP", is_dir);
            });
            let has_zip_icon = output.shapes.iter().any(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect) => rect.stroke.color == theme.accent && rect.rect.size() == vec2(10.0, 13.0),
                _ => false,
            });
            assert_eq!(has_zip_icon, expected);
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn text_context_has_no_icon() {
        let theme = Theme::dark();
        let shapes = |with_icon: bool| {
            let ctx = Context::default();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 200.0))),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                if with_icon {
                    context_box(ui, &theme, "Local file system", false);
                } else {
                    context_text_box(ui, &theme, "Local file system");
                }
            });
            // The frame and the text; an icon adds shapes of its own.
            let n = output.shapes.len();
            output.drop_without_applying_deltas();
            n
        };
        assert!(shapes(false) < shapes(true));
    }

    #[test]
    fn embedded_viewport_shows_dialog_contents() {
        let ctx = Context::default();
        let mut window = DialogWindow::new(&ctx, 1, "Test dialog".to_owned());
        let theme = Theme::light();
        let icon = Arc::new(IconData { rgba: Vec::new(), width: 0, height: 0 });
        let env = WindowEnv { theme: &theme, icon: &icon, main_window: None };
        let mut result = None;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            result = window.show(ui.ctx(), &env, |ui, own_window| {
                ui.label("Dialog contents");
                own_window
            }).inner;
        });
        output.drop_without_applying_deltas();
        assert!(window.embedded);
        assert_eq!(result, Some(false));
    }

    #[test]
    fn buttons_know_where_the_pointer_is() {
        // `pointer_state` predicts the button's id: it must be the one the
        // button gets, and the state must follow the pointer.
        let ctx = Context::default();
        let theme = Theme::light();
        let mut ids = (egui::Id::NULL, egui::Id::NULL);
        let mut rect = egui::Rect::NOTHING;
        let mut states = Vec::new();
        let screen = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 300.0));
        for frame in 0..4 {
            let mut events = Vec::new();
            if frame >= 1 {
                events.push(egui::Event::PointerMoved(rect.center()));
            }
            if frame == 3 {
                events.push(egui::Event::PointerButton {
                    pos: rect.center(),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                });
            }
            let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let output = ctx.run_ui(input, |ui| {
                // As `footer` does: predict, then add.
                let predicted = ui.next_auto_id();
                states.push(pointer_state(ui, predicted));
                let fill = filled(&theme, theme.accent, *states.last().unwrap());
                let b = ui.add(egui::Button::new("OK").fill(fill).min_size(BUTTON));
                ids = (predicted, b.id);
                rect = b.rect;
            });
            output.drop_without_applying_deltas();
        }
        assert_eq!(ids.0, ids.1);
        assert_eq!(states[0], PointerState::None);
        assert_eq!(states[2], PointerState::Hovered);
        assert_eq!(states[3], PointerState::Pressed);
        assert!(filled(&theme, theme.accent, PointerState::Hovered) != theme.accent);
    }
}

/// A line that opens (or closes) what is under it: a triangle, `label`,
/// and `summary` (what is set there). A click, or Enter or Space with the
/// keyboard on it (or Alt and `key`), opens or closes it.
pub fn disclosure(ui: &mut Ui, theme: &Theme, id: Id, open: bool, label: &str, key: char, summary: &str) -> egui::Response {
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
    let shown = p.text(pos2(rect.left() + 22.0, rect.center().y), egui::Align2::LEFT_CENTER, label, FontId::proportional(13.5), theme.text);
    key_badge(ui, theme, rect.left() + 2.0, rect.center().y, key, Some(id));
    let room = rect.right() - shown.right() - 18.0;
    let mut job = egui::text::LayoutJob::single_section(summary.to_owned(), egui::TextFormat::simple(FontId::proportional(13.0), theme.muted));
    job.wrap = egui::text::TextWrapping::truncate_at_width(room.max(0.0));
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    p.galley(pos2(shown.right() + 10.0, rect.center().y - galley.size().y / 2.0), galley, theme.muted);
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{label}: {summary}")));
    r
}
