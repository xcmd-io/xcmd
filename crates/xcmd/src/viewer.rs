//! The file viewer (F3, Shift+F3): a file as text or as hex, read only
//! where it is looked at.
//!
//! A [`Viewer`] shows one file at a time. In the *pane* (Shift+F3) it takes
//! the place of the other side's file list and follows the cursor: the app
//! calls [`Viewer::follow`] every frame. In a *window* of its own (F3) it
//! shows the file it was opened with. Reading happens on the viewer's own
//! thread ([`xcmd_core::view::loader`]); the UI only draws what has been
//! read and asks for the blocks it is missing.
//!
//! The scroll position is a byte offset (the start of the top row), never
//! a line number, so new estimates of the file's length move the scrollbar
//! but not the text. The viewer draws its own scrollbar: egui's scroll
//! areas measure in `f32` points, which is not enough for large files.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, pos2, vec2, Align2, Color32, CursorIcon, FontId, Key, Modifiers, Rect, Sense, Stroke, Ui, Vec2};
use xcmd_core::view::detect::{Detected, Kind};
use xcmd_core::view::doc::{Doc, BLOCK};
use xcmd_core::view::loader::{FileState, FileView, Loader};
use xcmd_core::view::text::{self, TextPos};

use crate::dialog::{DialogWindow, WindowEnv};
use crate::fmt;
use crate::theme::Theme;

const HEADER_H: f32 = 38.0;
const FOOTER_H: f32 = 26.0;
const LINE_H: f32 = 18.0;
const FONT_SIZE: f32 = 13.0;
const PAD: f32 = 10.0;
const BAR_W: f32 = 12.0;
const MIN_THUMB: f32 = 24.0;
/// How long the file before stays on screen while the next one opens, so
/// moving through files doesn't flash an empty view.
const KEEP_PREVIOUS: Duration = Duration::from_millis(150);
/// Columns ← and → scroll by.
const H_STEP: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Text,
    Hex,
}

/// What the viewer shows.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Target {
    File { path: String, name: String },
    /// Something that isn't viewed: a folder, a file of a plugin that can't
    /// be read from here.
    Note { title: String, text: String },
    Nothing,
}

/// What the viewer asks of the app.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// Clicked: it takes the keyboard.
    Focus,
    /// The pane's ⧉ button or F3: show the file in a window instead.
    PopOut,
    Close,
    /// Tab in the pane: the keyboard goes back to the file list.
    ToList,
}

/// How the viewer is drawn.
pub struct Look<'a> {
    pub theme: &'a Theme,
    /// It has the keyboard (drawn with the active border).
    pub focused: bool,
    /// In a window of its own (else in the pane).
    pub in_window: bool,
    /// Where the side's current tab joins the pane (see `panel::outline`).
    pub attached: Option<(f32, f32)>,
}

/// What the scrollbar was asked to do.
enum ScrollTo {
    /// Show this fraction (0–1) of the way down.
    Fraction(f64),
    Page(i64),
}

pub struct Viewer {
    /// Makes its widget ids unique (several viewers can be open).
    uid: u64,
    loader: Loader,
    target: Target,
    shown: Option<Arc<FileView>>,
    /// Being opened, to be shown instead (with when it was asked for).
    next: Option<(Arc<FileView>, Instant)>,
    mode: Mode,
    /// The mode chosen by hand, kept for files of that kind.
    chosen: Option<(Kind, Mode)>,
    /// The shown file's mode has been decided.
    mode_set: bool,
    wrap: bool,
    /// Text: the top of the view. Hex: its top row.
    top: TextPos,
    hex_top: u64,
    /// Text without wrapping: columns scrolled to the right.
    hscroll: usize,
    /// Lines still to scroll once their blocks are read.
    pending: i64,
    /// Go to the end once the last blocks are read.
    to_end: bool,
    /// Show the row this offset is in once its block is read.
    jump: Option<u64>,
    /// Wheel movement not yet a whole line.
    wheel: Vec2,
    /// The blocks asked for last, so the same request isn't sent every frame.
    asked: Vec<u64>,
    /// From the last frame: lines on screen, wrapping width, hex bytes per row.
    visible: usize,
    cols: Option<usize>,
    bpr: usize,
    /// While the thumb is dragged: where in the thumb it was grabbed.
    grab: Option<f32>,
}

impl Viewer {
    pub fn new(ctx: &egui::Context) -> Self {
        let ctx = ctx.clone();
        // Immediate viewports are drawn in the main window's frame.
        let waker = Arc::new(move || ctx.request_repaint_of(egui::ViewportId::ROOT));
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Viewer {
            uid: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            loader: Loader::new(waker),
            target: Target::Nothing,
            shown: None,
            next: None,
            mode: Mode::Text,
            chosen: None,
            mode_set: false,
            wrap: false,
            top: TextPos::default(),
            hex_top: 0,
            hscroll: 0,
            pending: 0,
            to_end: false,
            jump: None,
            wheel: Vec2::ZERO,
            asked: Vec::new(),
            visible: 1,
            cols: None,
            bpr: 16,
            grab: None,
        }
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    /// Shows `target` (from now on; the pane calls this every frame).
    pub fn follow(&mut self, target: Target) {
        if target == self.target {
            return;
        }
        match &target {
            Target::File { path, .. } => {
                let path = PathBuf::from(path);
                let same = self.shown.as_ref().is_some_and(|v| v.path == path) && self.next.is_none();
                if !same {
                    self.next = Some((self.loader.open(path), Instant::now()));
                }
            }
            _ => {
                self.shown = None;
                self.next = None;
            }
        }
        self.target = target;
    }

    /// The file being opened takes the place of the one shown, once it has
    /// opened (or failed), or a moment has passed.
    fn promote(&mut self, ctx: &egui::Context) {
        let Some((view, since)) = &self.next else { return };
        let waited = since.elapsed();
        if view.is_opening() && waited < KEEP_PREVIOUS && self.shown.is_some() {
            ctx.request_repaint_after(KEEP_PREVIOUS - waited);
            return;
        }
        self.shown = Some(view.clone());
        self.next = None;
        self.top = TextPos::default();
        self.hex_top = 0;
        self.hscroll = 0;
        self.pending = 0;
        self.to_end = false;
        self.jump = None;
        self.asked.clear();
        self.mode_set = false;
        self.grab = None;
    }

    fn set_mode(&mut self, mode: Mode, kind: Option<Kind>) {
        if mode == self.mode {
            return;
        }
        // Keep the place: the same bytes at the top.
        match mode {
            Mode::Hex => self.hex_top = self.top.row / self.bpr as u64,
            Mode::Text => self.jump = Some(self.hex_top * self.bpr as u64),
        }
        self.pending = 0;
        self.mode = mode;
        if let Some(kind) = kind {
            self.chosen = Some((kind, mode));
        }
    }

    fn shown_kind(&self) -> Option<Kind> {
        let view = self.shown.as_ref()?;
        match &*view.state() {
            FileState::Open { detected, .. } => Some(detected.kind),
            _ => None,
        }
    }

    /// A key, while the viewer has the keyboard. `None`: not one of its keys.
    pub fn key(&mut self, key: Key, m: Modifiers, in_window: bool) -> Option<Option<Action>> {
        if m.alt || (m.command && !matches!(key, Key::Home | Key::End)) {
            return None;
        }
        if m.shift {
            return match key {
                Key::F3 if !in_window => Some(Some(Action::Close)),
                _ => None,
            };
        }
        let page = self.visible.saturating_sub(1).max(1) as i64;
        match key {
            Key::ArrowDown => self.pending += 1,
            Key::ArrowUp => self.pending -= 1,
            Key::PageDown | Key::Space => self.pending += page,
            Key::PageUp => self.pending -= page,
            Key::Home => {
                self.pending = 0;
                self.to_end = false;
                self.jump = None;
                self.top = TextPos::default();
                self.hex_top = 0;
                self.hscroll = 0;
            }
            Key::End => {
                self.pending = 0;
                self.jump = None;
                self.to_end = true;
            }
            Key::ArrowLeft => self.hscroll = self.hscroll.saturating_sub(H_STEP),
            Key::ArrowRight if self.mode == Mode::Text && !self.wrap => self.hscroll += H_STEP,
            Key::Num1 | Key::T => self.set_mode(Mode::Text, self.shown_kind()),
            Key::Num2 | Key::H => self.set_mode(Mode::Hex, self.shown_kind()),
            Key::W => self.toggle_wrap(),
            Key::Escape => return Some(Some(Action::Close)),
            Key::F3 if in_window => return Some(Some(Action::Close)),
            Key::F3 => return Some(Some(Action::PopOut)),
            Key::Tab if !in_window => return Some(Some(Action::ToList)),
            _ => return None,
        }
        Some(None)
    }

    fn toggle_wrap(&mut self) {
        self.wrap = !self.wrap;
        self.top.sub = 0;
        self.hscroll = 0;
    }

    /// Draws the viewer in all of `ui`'s available space.
    pub fn show(&mut self, ui: &mut Ui, look: Look<'_>) -> Vec<Action> {
        let theme = look.theme;
        let mut actions = Vec::new();
        self.promote(ui.ctx());
        let outer = ui.available_rect_before_wrap();
        ui.allocate_rect(outer, Sense::hover());
        let over = ui.rect_contains_pointer(outer);
        if over && ui.input(|i| i.pointer.any_pressed()) {
            actions.push(Action::Focus);
        }
        let painter = ui.painter().clone();
        if look.in_window {
            painter.rect_filled(outer, 0.0, theme.panel);
        } else {
            let border = if look.focused { theme.border_active } else { theme.border };
            crate::panel::outline(&painter, outer, look.attached, theme.panel, Stroke::new(1.0_f32, border));
        }

        let header = Rect::from_min_size(outer.min, vec2(outer.width(), HEADER_H));
        let footer = Rect::from_min_max(pos2(outer.left(), outer.bottom() - FOOTER_H), outer.max);
        painter.hline(outer.left() + 1.0..=outer.right() - 1.0, header.bottom(), Stroke::new(1.0_f32, theme.border));
        painter.hline(outer.left() + 1.0..=outer.right() - 1.0, footer.top(), Stroke::new(1.0_f32, theme.border));
        let body = Rect::from_min_max(pos2(outer.left() + 1.0, header.bottom() + 1.0), pos2(outer.right() - 1.0, footer.top() - 1.0));

        let file = self.shown.clone();
        let detected = file.as_ref().and_then(|v| match &*v.state() {
            FileState::Open { detected, .. } => Some(*detected),
            _ => None,
        });
        if let (Some(d), false) = (detected, self.mode_set) {
            self.mode = match self.chosen {
                Some((kind, mode)) if kind == d.kind => mode,
                _ if d.kind == Kind::Text => Mode::Text,
                _ => Mode::Hex,
            };
            self.mode_set = true;
        }

        self.header(ui, header, &look, detected.is_some(), &mut actions);
        if over {
            self.wheel_input(ui);
        }

        let (left, right) = match self.target.clone() {
            Target::Nothing => (String::new(), String::new()),
            Target::Note { title, text } => {
                note(&painter, body, theme, &title, &text);
                (String::new(), String::new())
            }
            Target::File { .. } => match &file {
                Some(view) => self.file_body(ui, body, theme, view),
                None => {
                    if self.next.as_ref().is_some_and(|(_, t)| t.elapsed() >= KEEP_PREVIOUS) {
                        note(&painter, body, theme, "", "Opening…");
                    }
                    (String::new(), String::new())
                }
            },
        };
        let font = FontId::proportional(12.0);
        let right_w = painter.text(pos2(footer.right() - 12.0, footer.center().y), Align2::RIGHT_CENTER, right, font.clone(), theme.muted).width();
        let left_w = (footer.width() - right_w - 36.0).max(20.0);
        let galley = crate::panel::elide_end(ui, &left, font, theme.muted, left_w);
        painter.galley(pos2(footer.left() + 12.0, footer.center().y - galley.size().y / 2.0), galley, theme.muted);
        actions
    }

    /// The file's name, and the buttons: Text / Hex, Wrap, ⧉ (pane), ✕.
    fn header(&mut self, ui: &mut Ui, header: Rect, look: &Look<'_>, has_file: bool, actions: &mut Vec<Action>) {
        let theme = look.theme;
        let painter = ui.painter().clone();
        let mut x = header.right() - 8.0;
        let y = header.center().y;
        let id = egui::Id::unique(("xcmd-viewer-header", self.uid));
        let tip = if look.in_window { "Close (Esc)" } else { "Close (Esc, Shift+F3)" };
        let (r, close) = header_button(ui, theme, id.with("close"), &mut x, y, 26.0, false, true, tip);
        cross(&painter, r.center(), theme.muted);
        if close {
            actions.push(Action::Close);
        }
        if !look.in_window {
            let (r, pop) = header_button(ui, theme, id.with("pop"), &mut x, y, 26.0, false, has_file, "Open in a window (F3)");
            pop_out_icon(&painter, r.center(), if has_file { theme.muted } else { theme.disabled });
            if pop {
                actions.push(Action::PopOut);
            }
        }
        let text_mode = self.mode == Mode::Text;
        let font = FontId::proportional(12.5);
        let label = |r: Rect, s: &str, enabled: bool| {
            let color = if enabled { theme.text } else { theme.disabled };
            painter.text(r.center(), Align2::CENTER_CENTER, s, font.clone(), color);
        };
        x -= 6.0;
        let can_wrap = has_file && text_mode;
        let (r, wrap) = header_button(ui, theme, id.with("wrap"), &mut x, y, 48.0, self.wrap && can_wrap, can_wrap, "Wrap long lines (W)");
        label(r, "Wrap", can_wrap);
        if wrap {
            self.toggle_wrap();
        }
        x -= 6.0;
        let kind = self.shown_kind();
        let (r, hex) = header_button(ui, theme, id.with("hex"), &mut x, y, 40.0, !text_mode && has_file, has_file, "Hex (2)");
        label(r, "Hex", has_file);
        let (r, txt) = header_button(ui, theme, id.with("text"), &mut x, y, 44.0, text_mode && has_file, has_file, "Text (1)");
        label(r, "Text", has_file);
        if hex {
            self.set_mode(Mode::Hex, kind);
        }
        if txt {
            self.set_mode(Mode::Text, kind);
        }
        let name = match &self.target {
            Target::File { name, .. } => name.as_str(),
            Target::Note { title, .. } => title.as_str(),
            Target::Nothing => "",
        };
        let color = if look.focused || look.in_window { theme.text } else { theme.muted };
        let max_w = (x - header.left() - 20.0).max(30.0);
        let galley = crate::panel::elide_end(ui, name, FontId::proportional(15.0), color, max_w);
        painter.galley(pos2(header.left() + 12.0, y - galley.size().y / 2.0), galley, color);
    }

    /// The mouse wheel over the viewer: 3 lines a notch; sideways scrolls
    /// text that isn't wrapped. Ctrl+wheel stays the app's zoom.
    fn wheel_input(&mut self, ui: &Ui) {
        let visible = self.visible as f32;
        let delta = ui.input(|i| {
            let mut d = Vec2::ZERO;
            for e in &i.events {
                if let egui::Event::MouseWheel { unit, delta, modifiers, .. } = e {
                    if modifiers.command || modifiers.ctrl {
                        continue;
                    }
                    let lines = match unit {
                        egui::MouseWheelUnit::Line => *delta * 3.0,
                        egui::MouseWheelUnit::Point => *delta / LINE_H,
                        egui::MouseWheelUnit::Page => *delta * visible,
                    };
                    // Shift+wheel: sideways.
                    d += if modifiers.shift { vec2(lines.y, 0.0) } else { lines };
                }
            }
            d
        });
        self.wheel += delta;
        let down = (-self.wheel.y).trunc();
        if down != 0.0 {
            self.wheel.y += down;
            self.pending += down as i64;
        }
        let right = (-self.wheel.x * 2.0).trunc();
        if right != 0.0 {
            self.wheel.x += right / 2.0;
            if self.mode == Mode::Text && !self.wrap {
                self.hscroll = (self.hscroll as i64 + right as i64).max(0) as usize;
            }
        }
    }

    /// Draws the file's contents; returns the footer's left and right text.
    fn file_body(&mut self, ui: &mut Ui, body: Rect, theme: &Theme, view: &Arc<FileView>) -> (String, String) {
        let painter = ui.painter().clone();
        let mut state = view.state();
        if let FileState::Failed(message) = &*state {
            let message = message.clone();
            drop(state);
            note(&painter, body, theme, "Can't show this file", &message);
            return (String::new(), String::new());
        }
        let FileState::Open { doc, detected, error, .. } = &mut *state else { return (String::new(), String::new()) };
        let (detected, error) = (*detected, error.clone());
        let font = FontId::monospace(FONT_SIZE);
        let char_w = ui.fonts_mut(|f| f.layout_no_wrap("0123456789".to_owned(), font.clone(), Color32::WHITE)).size().x / 10.0;
        let content = Rect::from_min_max(pos2(body.left() + PAD, body.top() + 4.0), pos2(body.right() - BAR_W - 4.0, body.bottom()));
        let track = Rect::from_min_max(pos2(body.right() - BAR_W - 1.0, body.top() + 2.0), pos2(body.right() - 2.0, body.bottom() - 2.0));
        let visible = ((content.height() / LINE_H).floor() as usize).max(1);
        self.visible = visible;
        let p = painter.with_clip_rect(body.intersect(painter.clip_rect()));
        let mut want = Vec::new();
        let position = match self.mode {
            Mode::Text => self.text_body(ui, &p, doc, content, track, char_w, &font, theme, &mut want),
            Mode::Hex => self.hex_body(ui, &p, doc, content, track, char_w, &font, theme, &mut want),
        };
        let left = describe(&detected, self.mode, doc.len(), error.as_deref());
        drop(state);
        // Repeated requests only when something new is wanted.
        if want != self.asked {
            self.loader.want(view, want.clone());
            self.asked = want;
        }
        (left, position)
    }

    #[allow(clippy::too_many_arguments)]
    fn text_body(
        &mut self,
        ui: &mut Ui,
        p: &egui::Painter,
        doc: &mut Doc,
        content: Rect,
        track: Rect,
        char_w: f32,
        font: &FontId,
        theme: &Theme,
        want: &mut Vec<u64>,
    ) -> String {
        let visible = self.visible;
        let cols = self.wrap.then(|| ((content.width() / char_w).floor() as usize).max(1));
        if cols != self.cols {
            self.top.sub = 0;
            self.cols = cols;
        }
        if let Some(x) = self.jump {
            match doc.row_start(x) {
                Ok(s) => {
                    self.top = TextPos { row: s, sub: 0 };
                    self.jump = None;
                }
                Err(m) => want.push(m.0),
            }
        }
        if self.to_end {
            match text::last_page(doc, visible, cols) {
                Ok(pos) => {
                    self.top = pos;
                    self.to_end = false;
                }
                Err(m) => want.push(m.0),
            }
        }
        if self.pending != 0 && self.jump.is_none() && !self.to_end {
            let down = self.pending > 0;
            let s = text::scroll(doc, self.top, self.pending, cols);
            self.top = s.pos;
            self.pending = s.left;
            if let Some(m) = s.missing {
                want.push(m.0);
            }
            // Not past the last page, where the end has been read.
            if down && doc.missing(doc.len().saturating_sub(2 * BLOCK as u64), doc.len()).is_empty() {
                if let Ok(last) = text::last_page(doc, visible, cols) {
                    if (self.top.row, self.top.sub) > (last.row, last.sub) {
                        self.top = last;
                        self.pending = 0;
                    }
                }
            }
        }

        // Scrollbar.
        let total = doc.total_rows();
        let max = (total - visible as f64).max(0.0);
        let at = text::position(doc, self.top, cols);
        let fraction = if max > 0.0 { (at / max).clamp(0.0, 1.0) } else { 0.0 };
        let thumb = (visible as f64 / total.max(1.0)).min(1.0);
        match self.scrollbar(ui, track, fraction, thumb, theme) {
            Some(ScrollTo::Fraction(f)) if f >= 0.9999 => {
                self.to_end = true;
                self.jump = None;
            }
            Some(ScrollTo::Fraction(f)) => {
                self.to_end = false;
                self.pending = 0;
                let x = doc.offset_at(f * max);
                match doc.row_start(x) {
                    Ok(s) => {
                        self.top = TextPos { row: s, sub: 0 };
                        self.jump = None;
                    }
                    Err(m) => {
                        self.jump = Some(x);
                        want.push(m.0);
                    }
                }
            }
            Some(ScrollTo::Page(n)) => self.pending += n * visible.saturating_sub(1).max(1) as i64,
            None => {}
        }

        // The lines on screen.
        let max_chars = ((content.width() / char_w).ceil() as usize + 1).max(1);
        let mut pos = self.top;
        let mut y = content.top();
        let mut end = self.top.row;
        let mut drawn = 0;
        while drawn < visible + 1 {
            let chars = match text::row_text(doc, pos.row) {
                Ok(c) => c,
                Err(m) => {
                    want.push(m.0);
                    if drawn == 0 {
                        p.text(content.left_top(), Align2::LEFT_TOP, "Reading…", font.clone(), theme.faint);
                    }
                    break;
                }
            };
            let lines = text::screen_lines(chars.len(), cols);
            for k in pos.sub..lines {
                let piece: String = match cols {
                    Some(c) => chars[(k * c).min(chars.len())..((k + 1) * c).min(chars.len())].iter().collect(),
                    None => chars.iter().skip(self.hscroll).take(max_chars).collect(),
                };
                p.text(pos2(content.left(), y), Align2::LEFT_TOP, piece, font.clone(), theme.text);
                y += LINE_H;
                drawn += 1;
                if drawn > visible {
                    break;
                }
            }
            match doc.next_row(pos.row) {
                Ok(Some(next)) => {
                    end = next;
                    pos = TextPos { row: next, sub: 0 };
                }
                Ok(None) => {
                    end = doc.len();
                    break;
                }
                Err(m) => {
                    want.push(m.0);
                    break;
                }
            }
        }
        // Read ahead: a block before and after what is on screen.
        for b in doc.missing(self.top.row.saturating_sub(BLOCK as u64), end.saturating_add(BLOCK as u64)) {
            if !want.contains(&b) {
                want.push(b);
            }
        }

        let percent = (fraction * 100.0).round();
        let line = match doc.line_number(self.top.row) {
            Some(n) => match doc.line_count() {
                Some(of) => format!("Line {} of {}", grouped(n), grouped(of)),
                None => format!("Line {} of ~{}", grouped(n), rough(total)),
            },
            None => format!("Line ~{} of ~{}", rough(at + 1.0), rough(total)),
        };
        format!("{line}  ·  {percent}%")
    }

    #[allow(clippy::too_many_arguments)]
    fn hex_body(
        &mut self,
        ui: &mut Ui,
        p: &egui::Painter,
        doc: &mut Doc,
        content: Rect,
        track: Rect,
        char_w: f32,
        font: &FontId,
        theme: &Theme,
        want: &mut Vec<u64>,
    ) -> String {
        let visible = self.visible;
        let len = doc.len();
        let digits = (format!("{:X}", len.saturating_sub(1)).len()).max(8);
        let avail = (content.width() / char_w).floor() as usize;
        let width = |b: usize| digits + 2 + b * 3 + b / 8 + 1 + b;
        let bpr = [32, 16, 8].into_iter().find(|&b| width(b) <= avail).unwrap_or(4);
        if bpr != self.bpr {
            self.hex_top = self.hex_top * self.bpr as u64 / bpr as u64;
            self.bpr = bpr;
        }
        let rows = len.div_ceil(bpr as u64);
        let max_top = rows.saturating_sub(visible as u64);
        if let Some(x) = self.jump.take() {
            self.hex_top = x / bpr as u64;
        }
        if self.to_end {
            self.hex_top = max_top;
            self.to_end = false;
        }
        self.hex_top = (self.hex_top as i64 + self.pending).clamp(0, max_top as i64) as u64;
        self.pending = 0;

        let fraction = if max_top > 0 { self.hex_top as f64 / max_top as f64 } else { 0.0 };
        let thumb = if rows > 0 { (visible as f64 / rows as f64).min(1.0) } else { 1.0 };
        match self.scrollbar(ui, track, fraction, thumb, theme) {
            Some(ScrollTo::Fraction(f)) => self.hex_top = (f * max_top as f64).round() as u64,
            Some(ScrollTo::Page(n)) => {
                let page = visible.saturating_sub(1).max(1) as i64;
                self.hex_top = (self.hex_top as i64 + n * page).clamp(0, max_top as i64) as u64;
            }
            None => {}
        }

        let hex_x = content.left() + (digits + 2) as f32 * char_w;
        let chars_x = hex_x + (bpr * 3 + bpr / 8 + 1) as f32 * char_w;
        let first = self.hex_top * bpr as u64;
        let mut y = content.top();
        for r in 0..=visible as u64 {
            let off = first + r * bpr as u64;
            if off >= len {
                break;
            }
            p.text(pos2(content.left(), y), Align2::LEFT_TOP, format!("{off:0digits$X}"), font.clone(), theme.muted);
            match doc.bytes(off, (off + bpr as u64).min(len)) {
                Ok(bytes) => {
                    let mut hex = String::with_capacity(bpr * 3 + bpr / 8);
                    for (i, b) in bytes.iter().enumerate() {
                        if i > 0 && i % 8 == 0 {
                            hex.push(' ');
                        }
                        hex.push_str(&format!("{b:02X} "));
                    }
                    let chars: String = bytes.iter().map(|&b| if (0x20..0x7F).contains(&b) { b as char } else { '.' }).collect();
                    p.text(pos2(hex_x, y), Align2::LEFT_TOP, hex, font.clone(), theme.text);
                    p.text(pos2(chars_x, y), Align2::LEFT_TOP, chars, font.clone(), theme.muted);
                }
                Err(m) => {
                    if !want.contains(&m.0) {
                        want.push(m.0);
                    }
                    p.text(pos2(hex_x, y), Align2::LEFT_TOP, "…", font.clone(), theme.faint);
                }
            }
            y += LINE_H;
        }
        let end = first + (visible as u64 + 1) * bpr as u64;
        for b in doc.missing(first.saturating_sub(BLOCK as u64), end.saturating_add(BLOCK as u64).min(len)) {
            if !want.contains(&b) {
                want.push(b);
            }
        }
        let percent = (fraction * 100.0).round();
        format!("Offset {first:X} of {len:X}  ·  {percent}%")
    }

    /// Draws the scrollbar with its thumb `fraction` of the way down and
    /// `thumb` of the track long; returns what the mouse asked for.
    fn scrollbar(&mut self, ui: &mut Ui, track: Rect, fraction: f64, thumb: f64, theme: &Theme) -> Option<ScrollTo> {
        if thumb >= 1.0 && self.grab.is_none() {
            return None; // all of it fits
        }
        let id = egui::Id::unique(("xcmd-viewer-scrollbar", self.uid));
        let thumb_h = (track.height() * thumb as f32).max(MIN_THUMB).min(track.height());
        let room = (track.height() - thumb_h).max(1.0);
        let resp = ui.interact(track, id, Sense::click_and_drag());
        let pointer = resp.interact_pointer_pos();
        // Not dragging: the thumb eases to where the text is (the estimate
        // can change as blocks are read).
        let shown = if self.grab.is_some() {
            fraction as f32
        } else {
            ui.ctx().animate_value_with_time(id.with("thumb"), fraction as f32, 0.12)
        };
        let thumb_rect = |f: f32| Rect::from_min_size(pos2(track.left() + 2.0, track.top() + room * f), vec2(track.width() - 4.0, thumb_h));
        let mut out = None;
        if resp.drag_started() {
            if let Some(p) = pointer {
                let r = thumb_rect(shown);
                // Grabbed on the thumb: it keeps that spot under the pointer.
                // Elsewhere: the thumb's middle jumps there.
                self.grab = Some(if r.contains(p) { p.y - r.top() } else { thumb_h / 2.0 });
            }
        }
        let mut drawn = shown;
        if let (Some(grab), Some(p)) = (self.grab, pointer) {
            if resp.dragged() {
                let f = ((p.y - grab - track.top()) / room).clamp(0.0, 1.0);
                drawn = f;
                if (f - fraction as f32).abs() > 1e-6 {
                    out = Some(ScrollTo::Fraction(f as f64));
                }
            }
        }
        if !resp.dragged() && !resp.drag_started() {
            self.grab = None;
            if resp.clicked() {
                if let Some(p) = pointer {
                    let r = thumb_rect(shown);
                    if p.y < r.top() {
                        out = Some(ScrollTo::Page(-1));
                    } else if p.y > r.bottom() {
                        out = Some(ScrollTo::Page(1));
                    }
                }
            }
        }
        let hot = resp.hovered() || self.grab.is_some();
        if hot {
            ui.ctx().set_cursor_icon(CursorIcon::Default);
        }
        let color = if self.grab.is_some() {
            theme.muted
        } else if hot {
            theme.faint
        } else {
            theme.border
        };
        ui.painter().rect_filled(thumb_rect(drawn), 4.0, color);
        if self.grab.is_some() || (shown - fraction as f32).abs() > 1e-4 {
            ui.ctx().request_repaint();
        }
        out
    }
}

/// A button in the header: `w` wide, its right edge at `x` (which moves on
/// to the left of it), centred on `y`. Returns where it is and whether it
/// was clicked.
#[allow(clippy::too_many_arguments)]
fn header_button(ui: &mut Ui, theme: &Theme, id: egui::Id, x: &mut f32, y: f32, w: f32, on: bool, enabled: bool, tip: &str) -> (Rect, bool) {
    let r = Rect::from_min_size(pos2(*x - w, y - 12.0), vec2(w, 24.0));
    *x -= w + 4.0;
    let resp = ui.interact(r, id, if enabled { Sense::click() } else { Sense::hover() });
    if on {
        ui.painter().rect_filled(r, 5.0, theme.selection_inactive);
    } else if enabled && resp.hovered() {
        ui.painter().rect_filled(r, 5.0, theme.hover);
    }
    let clicked = enabled && resp.clicked();
    resp.on_hover_text(tip);
    (r, clicked)
}

/// The footer's left part: what the file is.
fn describe(d: &Detected, mode: Mode, len: u64, error: Option<&str>) -> String {
    let what = match (d.kind, d.image) {
        (_, Some(format)) => format!("{format} image"),
        (Kind::Binary, None) => "Binary".to_owned(),
        (Kind::Text, None) => d.encoding.label().to_owned(),
    };
    let mode = match mode {
        Mode::Text => "Text",
        Mode::Hex => "Hex",
    };
    let mut s = format!("{mode}  ·  {what}  ·  {}", fmt::size(len));
    if let Some(e) = error {
        s.push_str(&format!("  ·  {e}"));
    }
    s
}

/// 1234567 → "1 234 567".
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

/// An estimate, rounded to what it is worth: "48 200", "2.1 M".
fn rough(n: f64) -> String {
    let n = n.max(0.0);
    if n >= 10_000_000.0 {
        format!("{:.0} M", n / 1e6)
    } else if n >= 1_000_000.0 {
        format!("{:.1} M", n / 1e6)
    } else if n >= 10_000.0 {
        grouped(((n / 100.0).round() * 100.0) as u64)
    } else {
        grouped(n.round() as u64)
    }
}

/// A message in the middle of the view.
fn note(p: &egui::Painter, body: Rect, theme: &Theme, title: &str, text: &str) {
    let c = pos2(body.center().x, body.top() + (body.height() * 0.35).min(160.0));
    if !title.is_empty() {
        p.text(c - vec2(0.0, 12.0), Align2::CENTER_CENTER, title, FontId::proportional(15.0), theme.text);
    }
    p.text(c + vec2(0.0, 12.0), Align2::CENTER_CENTER, text, FontId::proportional(13.0), theme.faint);
}

fn cross(p: &egui::Painter, c: egui::Pos2, color: Color32) {
    let d = 4.0;
    let stroke = Stroke::new(1.3_f32, color);
    p.line_segment([c + vec2(-d, -d), c + vec2(d, d)], stroke);
    p.line_segment([c + vec2(-d, d), c + vec2(d, -d)], stroke);
}

/// A window with an arrow out of its corner.
fn pop_out_icon(p: &egui::Painter, c: egui::Pos2, color: Color32) {
    let stroke = Stroke::new(1.3_f32, color);
    let r = Rect::from_center_size(c + vec2(-1.0, 1.0), vec2(10.0, 10.0));
    p.line_segment([r.left_top(), pos2(r.center().x, r.top())], stroke);
    p.line_segment([r.left_top(), r.left_bottom()], stroke);
    p.line_segment([r.left_bottom(), r.right_bottom()], stroke);
    p.line_segment([r.right_bottom(), pos2(r.right(), r.center().y)], stroke);
    let tip = r.right_top() + vec2(2.0, -2.0);
    p.line_segment([r.center(), tip], stroke);
    p.line_segment([tip, tip - vec2(4.5, 0.0)], stroke);
    p.line_segment([tip, tip + vec2(0.0, 4.5)], stroke);
}

/// A viewer in a window of its own (F3): it keeps showing its file.
pub struct ViewerWindow {
    pub win: DialogWindow,
    pub viewer: Viewer,
}

impl ViewerWindow {
    pub fn new(ctx: &egui::Context, n: u64, target: Target) -> Self {
        let title = match &target {
            Target::File { name, .. } | Target::Note { title: name, .. } => format!("{name} — Cross Commander"),
            Target::Nothing => "Cross Commander".to_owned(),
        };
        let win = DialogWindow::new(ctx, n, title).resizable(vec2(920.0, 660.0), vec2(420.0, 240.0)).standalone();
        let mut viewer = Viewer::new(ctx);
        viewer.follow(target);
        ViewerWindow { win, viewer }
    }

    /// Shows the window for this frame; false when it is to close.
    pub fn show(&mut self, ctx: &egui::Context, env: &WindowEnv<'_>) -> bool {
        let viewer = &mut self.viewer;
        let theme = env.theme;
        let shown = self.win.show(ctx, env, |ui, own_window| {
            let mut close = false;
            // Its own window has its own keyboard. Drawn inside the main
            // window, it shares the main window's (see `XcmdApp::handle_keys`).
            if own_window {
                let mut actions = Vec::new();
                ui.input_mut(|i| {
                    i.events.retain(|e| match e {
                        egui::Event::Key { key, pressed: true, modifiers, .. } => match viewer.key(*key, *modifiers, true) {
                            Some(a) => {
                                actions.extend(a);
                                false
                            }
                            None => true,
                        },
                        _ => true,
                    })
                });
                close |= actions.contains(&Action::Close);
            }
            let look = Look { theme, focused: true, in_window: true, attached: None };
            close |= viewer.show(ui, look).contains(&Action::Close);
            close
        });
        !(shown.close_requested || shown.inner.unwrap_or(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_for_the_footer() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1000), "1 000");
        assert_eq!(grouped(1234567), "1 234 567");
        assert_eq!(rough(48_234.0), "48 200");
        assert_eq!(rough(2_140_000.0), "2.1 M");
        assert_eq!(rough(31_000_000.0), "31 M");
        assert_eq!(rough(12.4), "12");
    }
}
