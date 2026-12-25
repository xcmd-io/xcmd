//! The file viewer (F3, Shift+F3): a file as text, as hex, or as an image;
//! text and hex read only where they are looked at.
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

use crate::autoscroll::Area as _;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{self, pos2, vec2, Align2, Color32, CursorIcon, FontId, Key, Modifiers, Pos2, Rect, Sense, Stroke, Ui, Vec2};
use xcmd_core::edit::LineEdit;
use xcmd_core::host::PluginHost;
use xcmd_core::view::detect::{Detected, Kind};
use xcmd_core::view::doc::{Doc, LineEnds, BLOCK};
use xcmd_core::view::encoding::{self, Encoding};
use xcmd_core::view::format::FormatKind;
use xcmd_core::view::loader::{Change, FileState, FileView, Loader, MAX_READ};
use xcmd_core::view::goto;
use xcmd_core::view::search::{self as find, Direction, Needle, Outcome, Pattern, Running, Searcher, Task};
use xcmd_core::view::text::{self, RowLayout, TextError, TextPos};

use crate::dialog::{DialogWindow, WindowEnv};
use crate::fmt;
use crate::highlight::{self, Highlight};
use crate::picture::{self, Decoder};
use crate::theme::Theme;

mod compare;
mod csv;
mod csv_source;

const HEADER_H: f32 = 38.0;
/// The search bar's height: a footer's, like the list's search box.
const FIND_H: f32 = 26.0;
const FOOTER_H: f32 = 26.0;
const LINE_H: f32 = 18.0;
/// Where the middle of a line's text is, from the line's top: the font's
/// box is centered in the line, as in the file list.
const TEXT_MID: f32 = LINE_H / 2.0;
const FONT_SIZE: f32 = 13.0;
const PAD: f32 = 10.0;
const BAR_W: f32 = 12.0;
const MIN_THUMB: f32 = 24.0;
/// How long the file before stays on screen while the next one opens, so
/// moving through files doesn't flash an empty view.
const KEEP_PREVIOUS: Duration = Duration::from_millis(150);
/// Columns kept between the cursor and the view's left or right edge.
const H_MARGIN: usize = 4;
/// How long a message ("Copied 1.2 KB") shows in the footer.
const NOTICE: Duration = Duration::from_secs(3);
/// Decoded images kept, so going back to one shows it at once.
const PICTURES: usize = 4;
/// Image zoom limits, and the step of a key or a wheel notch.
const MAX_ZOOM: f32 = 32.0;
const MIN_ZOOM: f32 = 0.01;
const ZOOM_STEP: f32 = 1.25;
/// Points the arrow keys move a zoomed-in image by.
const PAN_STEP: f32 = 60.0;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Mode {
    Text,
    Hex,
    Image,
    Table,
}

/// Where a value viewed from a file made for it is from: `at`, a table,
/// and `item` in it, a row (`Id=7`). A window shows both; the viewer below
/// the rows only the row, since the table is over them.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Place {
    pub at: String,
    pub item: String,
}

impl Place {
    fn whole(&self) -> String {
        format!("{} · {}", self.at, self.item)
    }
}

/// What the viewer shows.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Target {
    /// `place`: where it is shown as being, instead of its folder (a
    /// table's cell, viewed from a file made for it).
    File { path: String, name: String, place: Option<Place> },
    RemoteFile { path: String, name: String, host: RemoteHost },
    /// Something that isn't viewed: a folder, a file of a plugin that can't
    /// be read from here.
    Note { title: String, text: String },
    Nothing,
}

#[derive(Clone)]
pub struct RemoteHost(pub Arc<PluginHost>);

impl std::fmt::Debug for RemoteHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RemoteHost").field(&self.0.info.name).finish()
    }
}

impl PartialEq for RemoteHost {
    fn eq(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
}

impl Eq for RemoteHost {}

fn same_file(a: &Target, b: &Target) -> bool {
    match (a, b) {
        (Target::File { path: a, .. }, Target::File { path: b, .. }) => a == b,
        (Target::RemoteFile { path: a, host: ah, .. }, Target::RemoteFile { path: b, host: bh, .. }) => a == b && ah == bh,
        _ => false,
    }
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
    /// Its surface and border are drawn by the app, joined to the list's
    /// beside it (see `panel::joined_outline`).
    pub joined: bool,
}

/// Where a key moves the cursor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Motion {
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    /// The start / end of the line (hex: of the row).
    LineStart,
    LineEnd,
    /// The start / end of the file.
    Start,
    End,
    /// Ctrl+← / →: by words (hex: by groups of 8 bytes).
    WordLeft,
    WordRight,
}

/// Scrolling by the middle button: held and moved away from where it was
/// pressed, faster the further; clicked without moving, until the next
/// click or key.
struct Autoscroll {
    origin: Pos2,
    since: Instant,
    /// Still held since the press (not latched by a quick click).
    held: bool,
    /// Moved out of the still zone since the press.
    moved: bool,
    /// The lines and columns not scrolled yet.
    acc: Vec2,
}

/// How far the mouse can be from where the middle button was pressed
/// without scrolling.
const AUTO_STILL: f32 = 6.0;

/// What a key asked for, done when the file's state is at hand (and the
/// blocks it needs are read).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    /// Move the cursor; `true`: extending the selection.
    Move(Motion, bool),
    SelectAll,
    Copy,
    /// Scroll the view, not the cursor.
    Lines(i64),
    /// Search for the next match (`true`: from where typing started, the
    /// text having changed).
    Find(Direction, bool),
    /// Go to what the Go to bar says.
    Go,
    /// Put the cursor at this offset (`true`: at the start of its line),
    /// with the view round it.
    GoTo(u64, bool),
    Zoom(Zoom),
}

/// Image zoom keys.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Zoom {
    In,
    Out,
    /// The whole image in the view (never enlarged).
    Fit,
    /// One pixel of the image on one pixel of the screen.
    Actual,
}

/// An image on the GPU.
struct ShownPicture {
    texture: egui::TextureHandle,
    /// Its size in the file, in pixels.
    width: u32,
    height: u32,
    svg: Option<Arc<resvg::usvg::Tree>>,
    raster_side: u32,
}

fn upload_picture(ctx: &egui::Context, uid: u64, p: picture::Picture) -> Arc<ShownPicture> {
    let raster_side = p.image.resolution()[0].max(p.image.resolution()[1]) as u32;
    let mut options = egui::TextureOptions::LINEAR;
    options.magnification = egui::TextureFilter::Nearest;
    options.mipmap_mode = Some(egui::TextureFilter::Linear);
    let texture = ctx.load_texture(format!("xcmd-viewer-{uid}"), p.image, options);
    Arc::new(ShownPicture { texture, width: p.width, height: p.height, svg: p.svg, raster_side })
}

fn svg_raster_side(width: u32, height: u32, zoom: f32, texture_limit: usize) -> u32 {
    let limit = texture_limit.clamp(1, 16 * 1024) as u32;
    ((width.max(height) as f32 * zoom).ceil() as u32).clamp(1, limit)
}

/// A decoded image is reused for the same file, unchanged.
type PictureKey = (PathBuf, Option<SystemTime>);

enum Picture {
    Reading(Receiver<io::Result<Vec<u8>>>, Instant),
    Decoding(Receiver<picture::Answer>, Instant),
    Ready(Arc<ShownPicture>),
    Failed(String),
}

/// The search bar (Ctrl+F, F7, /).
struct Find {
    edit: LineEdit,
    match_case: bool,
    /// Only where it is a whole word (not for bytes).
    whole_words: bool,
    /// The text is a regular expression.
    regex: bool,
    /// The field has the keyboard (else the text has, the bar staying).
    typing: bool,
    /// What was last searched for, and its pattern, which also marks the
    /// matches on screen.
    needle: Option<(FindKey, Arc<Pattern>)>,
    /// A search going on, its direction, and the file's size.
    running: Option<(Running, Direction, u64)>,
    /// "Not found"…, and whether it is bad news.
    status: Option<(String, bool)>,
    /// Typing searches from here: where the last match (or the cursor) was.
    origin: u64,
    /// Put the selection in the field once the file's bytes are at hand.
    prefill: bool,
    /// The match found last: outlined while it is the selection.
    current: Option<(u64, u64)>,
}

/// The Go to bar (Ctrl+G): a line, an offset or a percentage.
struct GoTo {
    edit: LineEdit,
    /// Counting lines to the one asked for, and the file's size.
    running: Option<(Running, u64)>,
    status: Option<(String, bool)>,
}

/// What a search looks for: the text, Match case, a regular expression,
/// in Hex.
/// Text, match case, a regular expression, whole words, in Hex, encoding.
type FindKey = (String, bool, bool, bool, bool, Encoding);

/// A copy being read.
struct Copying {
    rx: Receiver<io::Result<Vec<u8>>>,
    /// As hex digits ("41 42 FF"), else as text.
    hex: bool,
    encoding: Encoding,
    /// Bytes of a byte order mark to leave out.
    skip: usize,
    /// More was selected than is copied at once.
    cut: bool,
}

/// A line drawn in Text mode, to find what the mouse is on.
struct TextLine {
    y: f32,
    row: u64,
    /// Index into the drawn rows' layouts.
    lay: usize,
    /// Its cells, and the cell at the view's left edge.
    start: usize,
    end: usize,
    full_start: usize,
    full_end: usize,
    left: usize,
    /// The row goes on on the next line (wrapped).
    wraps_on: bool,
}

/// What the scrollbar was asked to do.
enum ScrollTo {
    /// Show this fraction (0–1) of the way down.
    Fraction(f64),
    Page(i64),
}

impl Viewer {
    /// Which viewer it is (tests: one moved, not made again).
    #[cfg(test)]
    pub fn uid(&self) -> u64 {
        self.uid
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.end_packed();
    }
}

/// What decompressing a stream (or listing an archive) came to.
type Unpacking = io::Result<crate::unpack::Unpacked>;

/// The file shown is a compressed stream or an archive (see `unpack`):
/// being decompressed (or listed), or decompressed. Hex shows the
/// original's bytes; Text and Image what it holds (an archive: what files
/// it holds; Enter opens it as a folder).
struct Packed {
    /// Decompressing it, on a thread of its own.
    job: Option<(Receiver<Unpacking>, Arc<std::sync::atomic::AtomicBool>)>,
    unpacked: Option<crate::unpack::Unpacked>,
    /// The original is open (Hex), not what it holds.
    original: bool,
    /// Why it couldn't be decompressed.
    failed: Option<String>,
}

impl Packed {
    fn is_archive(&self) -> bool {
        self.unpacked.as_ref().is_some_and(|u| u.archive.is_some())
    }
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
    /// The mode chosen by hand, kept for files of that kind (text, binary;
    /// an image or not).
    chosen: Option<((Kind, bool), Mode)>,
    csv: Option<csv::Table>,
    csv_separator: Option<xcmd_core::view::csv::Separator>,
    csv_menu: Option<usize>,
    csv_button: Rect,
    /// The shown file's mode has been decided.
    mode_set: bool,
    wrap: bool,
    format: bool,
    format_kind: Option<FormatKind>,
    format_source: Option<(usize, u64, Encoding, String)>,
    format_waiting: bool,
    /// Text: the top of the view. Hex: its top row.
    top: TextPos,
    hex_top: u64,
    /// Text without wrapping: columns scrolled to the right.
    hscroll: usize,
    /// Lines still to scroll once their blocks are read.
    pending: i64,
    /// Go to the end once the last blocks are read.
    to_end: bool,
    /// The end of the file is on screen: if the file grows, the view
    /// follows it (as `tail -f` does).
    at_end: bool,
    /// The file's changes seen so far (see `loader::Change`).
    seen_version: u64,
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
    /// While the thumb is dragged: where in the thumb it was grabbed (of the
    /// scrollbar down the side, and of the one along the bottom).
    grab: Option<f32>,
    hgrab: Option<f32>,
    /// The thumbs let what is under them show through (in a comparison:
    /// the right side's marks of where the changes are; all its scrollbars
    /// look alike).
    pub(super) see_through: bool,
    /// Text without wrapping: a line on screen is wider than the view, so
    /// there is a scrollbar along the bottom (from the frame before).
    hbar: bool,
    /// The cursor, as a byte offset, and where the selection started: the
    /// selection is the bytes between them.
    caret: u64,
    anchor: u64,
    /// The column ↑ and ↓ keep to.
    goal: Option<usize>,
    /// Scroll so that the cursor can be seen (it was moved by a key).
    reveal: bool,
    /// Keys waiting to be done.
    ops: Vec<Op>,
    /// Selecting with the mouse; in Hex, from this byte.
    selecting: Option<u64>,
    autoscroll: Option<Autoscroll>,
    /// For screen readers, this frame: the node of what the view shows
    /// (the text, the bytes, the image, a message), and the lit item of
    /// either menu. Egui's keyboard focus goes to one of them, or
    /// to the field being typed in, while the viewer has the keys.
    body_node: Option<egui::Id>,
    menu_node: Option<egui::Id>,
    /// A press ended scrolling by the middle button: the mouse does nothing
    /// else until its buttons are up.
    swallow: bool,
    /// Hex: the cursor is in the characters' column (copying copies text).
    in_chars: bool,
    copying: Option<Copying>,
    notice: Option<(String, Instant)>,
    /// It has the keyboard: the cursor is drawn.
    focused: bool,
    /// Image mode: the decoding thread (started for the first image).
    decoder: Option<Decoder>,
    /// The shown file's image, and the one before (shown a moment while
    /// the next decodes).
    picture: Option<Picture>,
    previous: Option<Arc<ShownPicture>>,
    svg_pending: Option<(u32, Receiver<picture::Answer>)>,
    svg_failed: Option<u32>,
    /// Images decoded recently, by path and modification time.
    pictures: Vec<(PictureKey, Arc<ShownPicture>)>,
    /// The zoom (1: one image pixel a screen pixel); `None`: fit to the view.
    zoom: Option<f32>,
    /// Where the image's center is from the view's center.
    pan: Vec2,
    /// The image's scrollbars last frame, down and across: their room is
    /// taken from the view.
    img_bars: (bool, bool),
    /// The search bar, while open, and the thread searches run on.
    find: Option<Find>,
    searcher: Option<Searcher>,
    goto: Option<GoTo>,
    /// The encoding chosen by hand (it stays for the files that follow);
    /// `None`: the one detected.
    encoding: Option<Encoding>,
    /// The encoding menu, while open: the row lit (0: Automatic, then
    /// `encoding::ALL`), and where its button is.
    enc_menu: Option<usize>,
    enc_button: Rect,
    /// The grammar chosen by hand for the current file; `None`: detect
    /// from the name or first line.
    language: Option<String>,
    /// The file the language choice applies to, including while another opens.
    language_target: Target,
    /// The highlighting menu and its button.
    lang_menu: Option<usize>,
    lang_button: Rect,
    lang_query: LineEdit,
    lang_follow: bool,
    lang_shortcut: bool,
    /// The search text and options when the bar was closed (it opens with them).
    last_find: (String, bool, bool, bool),
    /// The last key was an Alt shortcut (Alt+C…): the text Windows makes of
    /// it ("c") is not typing.
    after_alt: bool,
    /// Text typed into the search field in this frame, and the field before
    /// it: when the text of an Alt shortcut comes before its key, the
    /// shortcut takes it out again.
    just_typed: Option<(String, LineEdit)>,
    /// Text mode: the colors of the code (see `highlight`).
    syntax: Highlight,
    ctx: egui::Context,
    /// The file shown was looked at for being a compressed stream, and
    /// what came of it.
    sniffed: bool,
    packed: Option<Packed>,
    /// The mode the next file opened takes (the original of a stream: Hex).
    force_mode: Option<Mode>,
    /// Enter on an archive asked for it to be opened as a folder.
    archive_request: bool,
}

impl Viewer {
    pub fn new(ctx: &egui::Context) -> Self {
        let own = ctx.clone();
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
            csv: None,
            csv_separator: None,
            csv_menu: None,
            csv_button: Rect::NOTHING,
            mode_set: false,
            wrap: false,
            format: false,
            format_kind: None,
            format_source: None,
            format_waiting: false,
            top: TextPos::default(),
            hex_top: 0,
            hscroll: 0,
            pending: 0,
            to_end: false,
            at_end: false,
            seen_version: 0,
            jump: None,
            wheel: Vec2::ZERO,
            asked: Vec::new(),
            visible: 1,
            cols: None,
            bpr: 16,
            grab: None,
            hgrab: None,
            see_through: false,
            hbar: false,
            caret: 0,
            anchor: 0,
            goal: None,
            reveal: false,
            ops: Vec::new(),
            selecting: None,
            autoscroll: None,
            swallow: false,
            body_node: None,
            menu_node: None,
            in_chars: false,
            copying: None,
            notice: None,
            focused: false,
            decoder: None,
            picture: None,
            previous: None,
            svg_pending: None,
            svg_failed: None,
            pictures: Vec::new(),
            zoom: None,
            pan: Vec2::ZERO,
            img_bars: (false, false),
            find: None,
            searcher: None,
            goto: None,
            encoding: None,
            enc_menu: None,
            enc_button: Rect::NOTHING,
            language: None,
            language_target: Target::Nothing,
            lang_menu: None,
            lang_button: Rect::NOTHING,
            lang_query: LineEdit::new(""),
            lang_follow: false,
            lang_shortcut: false,
            last_find: (String::new(), false, false, false),
            after_alt: false,
            just_typed: None,
            syntax: Highlight::new(&own),
            ctx: own,
            sniffed: false,
            packed: None,
            force_mode: None,
            archive_request: false,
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
        self.end_packed();
        if !same_file(&self.target, &target) {
            self.lang_menu = None;
        }
        match &target {
            Target::File { path, .. } => {
                let path = PathBuf::from(path);
                let same = self.shown.as_ref().is_some_and(|v| !v.is_remote() && v.path == path) && self.next.is_none();
                if !same {
                    self.next = Some((self.loader.open(path), Instant::now()));
                }
            }
            Target::RemoteFile { path, host, .. } => {
                self.next = Some((self.loader.open_remote(path.clone(), host.0.clone()), Instant::now()));
            }
            _ => {
                self.loader.cancel();
                self.shown = None;
                self.next = None;
                self.csv = None;
                self.csv_menu = None;
                self.language = None;
                self.language_target = Target::Nothing;
            }
        }
        self.target = target;
    }

    /// Reads the file shown again (`Ctrl+R` in a comparison), changed or
    /// not; it takes the place of the one shown once it has opened.
    pub(super) fn reopen(&mut self) {
        self.end_packed();
        match self.target.clone() {
            Target::File { path, .. } => self.next = Some((self.loader.open(PathBuf::from(path)), Instant::now())),
            Target::RemoteFile { path, host, .. } => self.next = Some((self.loader.open_remote(path, host.0), Instant::now())),
            _ => {}
        }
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
        if !same_file(&self.language_target, &self.target) {
            self.language = None;
            self.lang_menu = None;
        }
        self.language_target = self.target.clone();
        self.shown = Some(view.clone());
        self.next = None;
        // The search bar stays, for the next file, but nothing goes on.
        if let Some(s) = &self.searcher {
            s.stop();
        }
        if let Some(f) = &mut self.find {
            f.running = None;
            f.status = None;
            f.origin = 0;
        }
        self.top = TextPos::default();
        self.hex_top = 0;
        self.hscroll = 0;
        self.pending = 0;
        self.to_end = false;
        self.jump = None;
        self.asked.clear();
        self.mode_set = false;
        self.csv = None;
        self.csv_separator = None;
        self.csv_menu = None;
        self.grab = None;
        self.at_end = false;
        self.seen_version = 0;
        self.caret = 0;
        self.anchor = 0;
        self.goal = None;
        self.reveal = false;
        self.ops.clear();
        self.selecting = None;
        self.autoscroll = None;
        if let Some(Picture::Ready(p)) = self.picture.take() {
            self.previous = Some(p);
        }
        self.svg_pending = None;
        self.svg_failed = None;
        self.zoom = None;
        self.pan = Vec2::ZERO;
    }

    /// screen readers follow egui's keyboard focus: while the viewer has
    /// the keys, it is on what takes them (a footer menu, a bar's field,
    /// or the view), and egui doesn't move it on its own keys.
    fn a11y_focus(&self, ctx: &egui::Context) {
        if !self.focused {
            return;
        }
        let field = |bar: &str| egui::Id::unique((bar, self.uid)).with("field");
        let target = if self.lang_menu.is_some() {
            Some(egui::Id::unique(("xcmd-viewer-language-search", self.uid)))
        } else if self.enc_menu.is_some() || self.csv_menu.is_some() {
            self.menu_node
        } else if self.goto.is_some() {
            Some(field("xcmd-viewer-goto"))
        } else if self.find.as_ref().is_some_and(|f| f.typing) {
            Some(field("xcmd-viewer-find"))
        } else {
            self.body_node
        };
        let Some(id) = target else { return };
        let filter = egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true };
        ctx.memory_mut(|m| {
            if m.focused() != Some(id) {
                m.request_focus(id);
            }
            m.set_focus_lock_filter(id, filter);
        });
    }

    /// The text cursor is drawn: the viewer has the keyboard, not a bar or
    /// footer menu.
    fn shows_caret(&self) -> bool {
        self.focused
            && !self.find.as_ref().is_some_and(|f| f.typing)
            && self.goto.is_none()
            && self.enc_menu.is_none()
            && self.csv_menu.is_none()
            && self.lang_menu.is_none()
    }

    /// The selected bytes.
    fn selection(&self) -> (u64, u64) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }

    /// Ctrl+C: copies the selection (as text, or in Hex as hex digits).
    pub fn copy(&mut self) {
        if self.mode == Mode::Table {
            if let Some(table) = &mut self.csv {
                table.grid.input(&self.ctx, &egui::Event::Copy, true);
            }
            return;
        }
        self.ops.push(Op::Copy);
    }

    fn say(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now()));
    }

    fn set_mode(&mut self, mode: Mode, kind: Option<(Kind, bool)>) {
        if mode == self.mode {
            return;
        }
        // A compressed stream: Hex shows its bytes, the others what it holds.
        if let Some(p) = self.packed.as_mut().filter(|p| p.unpacked.is_some()) {
            let original = mode == Mode::Hex;
            if original != p.original {
                p.original = original;
                self.mode = mode;
                self.open_packed();
                return;
            }
        }
        if mode == Mode::Image && kind.is_some_and(|(_, image)| !image) {
            return self.say("This is not an image");
        }
        if mode == Mode::Table && !self.is_csv() {
            return self.say("This is not a CSV file");
        }
        // Keep the place: the same bytes at the top.
        match (self.mode, mode) {
            (Mode::Text, Mode::Hex) => self.hex_top = self.top.row / self.bpr as u64,
            (Mode::Hex, Mode::Text) => self.jump = Some(self.hex_top * self.bpr as u64),
            _ => {}
        }
        self.pending = 0;
        self.autoscroll = None;
        self.mode = mode;
        if mode == Mode::Table {
            self.close_find();
            self.goto = None;
            self.lang_menu = None;
            self.anchor = self.caret;
        } else {
            self.csv_menu = None;
            self.csv = None;
        }
        // (Not for a stream's two sides: they are one file.)
        if let (Some(kind), None) = (kind, &self.packed) {
            self.chosen = Some((kind, mode));
        }
    }

    /// Opens the side of the compressed stream wanted: the original (Hex)
    /// or what it holds.
    fn open_packed(&mut self) {
        let Some(p) = &self.packed else { return };
        let view = match (&p.unpacked, p.original, &self.target) {
            (Some(u), false, _) => self.loader.open(u.path.clone()),
            (_, true, Target::File { path, .. }) => self.loader.open(PathBuf::from(path)),
            (_, true, Target::RemoteFile { path, host, .. }) => self.loader.open_remote(path.clone(), host.0.clone()),
            _ => return,
        };
        self.force_mode = p.original.then_some(Mode::Hex);
        self.next = Some((view, Instant::now()));
    }

    /// The file shown changes: decompressing stops, its file goes.
    fn end_packed(&mut self) {
        self.sniffed = false;
        self.force_mode = None;
        if let Some(p) = self.packed.take() {
            if let Some((_, cancelled)) = &p.job {
                cancelled.store(true, std::sync::atomic::Ordering::Release);
            }
            if let Some(u) = &p.unpacked {
                crate::scratch::remove(&u.path);
            }
        }
    }

    /// Looks at the first bytes of the file shown, once: a stream of one
    /// file an archive plugin opens (gzip, xz) is decompressed, to show
    /// what it holds.
    fn sniff(&mut self) {
        if self.sniffed || self.packed.is_some() || self.next.is_some() {
            return;
        }
        let Some(view) = &self.shown else { return };
        let head = match &mut *view.state() {
            FileState::Open { doc, detected, .. } if detected.kind == Kind::Binary => {
                doc.bytes(0, doc.len().min(xcmd_protocol::MAX_CONTAINER_PROBE_BYTES as u64))
            }
            FileState::Opening => return,
            _ => Ok(Vec::new()),
        };
        // Not read yet: again next frame.
        let Ok(head) = head else { return };
        // The archive plugins haven't said what they open yet: again soon.
        if !head.is_empty() && crate::containers::inspected().is_none() {
            self.ctx.request_repaint_after(Duration::from_millis(200));
            return;
        }
        self.sniffed = true;
        if head.is_empty() {
            return;
        }
        let (packed, name) = match &self.target {
            Target::File { path, name, .. } => (crate::unpack::Packed::Local(PathBuf::from(path)), name.clone()),
            Target::RemoteFile { path, host, name } => (crate::unpack::Packed::Remote(host.0.clone(), path.clone()), name.clone()),
            _ => return,
        };
        let Some(found) = crate::containers::sniff(&head, &name) else { return };
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = self.ctx.clone();
        let stop = cancelled.clone();
        let spawned = std::thread::Builder::new().name("xcmd-unpack".into()).spawn(move || {
            let _ = tx.send(crate::unpack::unpack(packed, found, stop));
            ctx.request_repaint_of(egui::ViewportId::ROOT);
        });
        if spawned.is_ok() {
            self.packed = Some(Packed { job: Some((rx, cancelled)), unpacked: None, original: true, failed: None });
        }
    }

    /// Decompressing finished: what it holds is shown.
    fn poll_packed(&mut self) {
        let Some(p) = &mut self.packed else { return };
        let Some((rx, _)) = &p.job else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(io::Error::other("Decompressing stopped")),
        };
        p.job = None;
        match result {
            Ok(unpacked) => {
                p.unpacked = Some(unpacked);
                p.original = false;
                self.open_packed();
            }
            Err(e) => p.failed = Some(e.to_string()),
        }
    }

    /// Enter on an archive: the app opens it as a folder (it takes the
    /// target with [`Viewer::take_archive_request`]).
    fn request_archive(&mut self) -> bool {
        let archive = self.packed.as_ref().is_some_and(Packed::is_archive);
        if archive {
            self.archive_request = true;
        }
        archive
    }

    /// The archive shown, if Enter asked for it to be opened as a folder.
    pub fn take_archive_request(&mut self) -> Option<Target> {
        std::mem::take(&mut self.archive_request).then(|| self.target.clone())
            .or_else(|| self.csv.as_mut().and_then(|table| table.grid.take_archive_request()))
    }

    pub fn take_cell_window(&mut self, ctx: &egui::Context) -> Option<Viewer> {
        self.csv.as_mut().and_then(|table| table.grid.take_cell_window(ctx))
    }

    /// The size in the footer: of a compressed stream, its format and
    /// both sizes; of an archive, what it holds.
    fn size_label(&self, len: u64) -> String {
        self.packed_note().unwrap_or_else(|| fmt::size(len))
    }

    /// What the footer says of a compressed stream or an archive.
    fn packed_note(&self) -> Option<String> {
        let p = self.packed.as_ref()?;
        Some(match (&p.unpacked, &p.failed) {
            (Some(u), _) => u.note(),
            (None, Some(e)) => format!("couldn't be decompressed: {e}"),
            (None, None) => "decompressing…".into(),
        })
    }

    fn shown_kind(&self) -> Option<(Kind, bool)> {
        let view = self.shown.as_ref()?;
        match &*view.state() {
            FileState::Open { detected, .. } => Some((detected.kind, detected.image.is_some())),
            _ => None,
        }
    }

    /// An input event, while the viewer has the keyboard: keys, and text
    /// typed or pasted into the search field. `None`: not the viewer's.
    pub fn input(&mut self, e: &egui::Event, in_window: bool) -> Option<Option<Action>> {
        if self.enc_menu.is_some() || self.lang_menu.is_some() || self.csv_menu.is_some() {
            return self.menu_input(e);
        }
        if self.mode == Mode::Table {
            if let Some(table) = self.csv.as_mut().filter(|table| table.grid.pane_focused() || table.grid.takes(e)) {
                if let Some(action) = table.grid.input(&self.ctx, e, in_window) {
                    return Some(action);
                }
            }
        }
        if self.goto.is_some() {
            return self.goto_input(e);
        }
        let typing = self.find.as_ref().is_some_and(|f| f.typing);
        if let egui::Event::Text(_) = e {
            if std::mem::take(&mut self.after_alt) {
                return Some(None);
            }
        }
        match e {
            egui::Event::Key { key, pressed: true, modifiers: m, .. } => {
                // AltGr (Ctrl+Alt) types characters as usual.
                self.after_alt = m.alt && !m.command;
                if !self.after_alt {
                    self.just_typed = None;
                }
                if (m.command && !m.shift && !m.alt && *key == Key::F) || (m.is_none() && *key == Key::F7) {
                    self.open_find();
                    return Some(None);
                }
                if m.command && !m.shift && !m.alt && *key == Key::G {
                    self.open_goto();
                    return Some(None);
                }
                if typing {
                    return self.find_key(*key, *m);
                }
                if self.find.is_some() && !m.command && !m.alt {
                    match key {
                        // With the bar open, F3 finds the next match (Shift: the one before).
                        Key::F3 => {
                            let dir = if m.shift { Direction::Backward } else { Direction::Forward };
                            self.ops.push(Op::Find(dir, false));
                            return Some(None);
                        }
                        Key::Escape if !m.shift => {
                            self.close_find();
                            return Some(None);
                        }
                        _ => {}
                    }
                }
                self.key(*key, *m, in_window)
            }
            egui::Event::Text(t) if !typing && t == "/" => {
                self.open_find();
                Some(None)
            }
            egui::Event::Text(t) | egui::Event::Paste(t) if typing => {
                let line: String = t.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()).collect();
                if let (egui::Event::Text(_), Some(f)) = (e, &self.find) {
                    self.just_typed = Some((line.clone(), f.edit.clone()));
                }
                if !line.is_empty() {
                    self.edit_find(|e| {
                        e.insert(&line);
                        true
                    });
                }
                Some(None)
            }
            egui::Event::Copy => {
                match self.find.as_ref().filter(|f| f.typing) {
                    Some(f) => {
                        if let Some(t) = f.edit.selected_text() {
                            self.ctx.copy_text(t.to_owned());
                        }
                    }
                    None => self.copy(),
                }
                Some(None)
            }
            egui::Event::Cut if typing => {
                let mut cut = None;
                self.edit_find(|e| {
                    cut = e.cut();
                    cut.is_some()
                });
                if let Some(t) = cut {
                    self.ctx.copy_text(t);
                }
                Some(None)
            }
            _ => None,
        }
    }

    /// Ctrl+F, F7, /: opens the search bar, or puts the keyboard back in it.
    fn open_find(&mut self) {
        if matches!(self.mode, Mode::Image | Mode::Table) {
            return self.say("Search works in Text and Hex (1, 2)");
        }
        let origin = self.selection().0;
        match &mut self.find {
            Some(f) => {
                f.typing = true;
                f.edit.select_all();
                f.origin = origin;
                f.prefill = true;
            }
            None => {
                let (text, match_case, regex, whole_words) = self.last_find.clone();
                let mut edit = LineEdit::new(&text);
                edit.select_all();
                self.find = Some(Find {
                    edit,
                    match_case,
                    whole_words,
                    regex,
                    typing: true,
                    needle: None,
                    running: None,
                    status: None,
                    origin,
                    prefill: true,
                    current: None,
                })
            }
        }
    }

    fn close_find(&mut self) {
        if let Some(s) = &self.searcher {
            s.stop();
        }
        if let Some(f) = self.find.take() {
            self.last_find = (f.edit.text().to_owned(), f.match_case, f.regex, f.whole_words);
        }
    }

    /// Changes the search text; if it changed, searches again from where the
    /// typing started (so the match grows as more is typed).
    fn edit_find(&mut self, f: impl FnOnce(&mut LineEdit) -> bool) {
        let Some(find) = self.find.as_mut() else { return };
        let before = find.edit.text().to_owned();
        f(&mut find.edit);
        if find.edit.text() != before {
            self.restart_find();
        }
    }

    fn restart_find(&mut self) {
        let Some(find) = self.find.as_mut() else { return };
        find.status = None;
        if find.edit.is_empty() {
            find.running = None;
            find.needle = None;
            if let Some(s) = &self.searcher {
                s.stop();
            }
            // Back where it started.
            let origin = find.origin;
            (self.anchor, self.caret) = (origin, origin);
            return;
        }
        self.ops.retain(|o| !matches!(o, Op::Find(..)));
        self.ops.push(Op::Find(Direction::Forward, true));
    }

    /// Keys while a footer menu is open: ↑ ↓ Home End, Enter, Esc.
    fn menu_input(&mut self, e: &egui::Event) -> Option<Option<Action>> {
        if let Some(lit) = self.csv_menu {
            if let egui::Event::Key { key, pressed: true, .. } = e {
                match key {
                    Key::ArrowDown => self.csv_menu = Some((lit + 1) % 4),
                    Key::ArrowUp => self.csv_menu = Some((lit + 3) % 4),
                    Key::Home | Key::PageUp => self.csv_menu = Some(0),
                    Key::End | Key::PageDown => self.csv_menu = Some(3),
                    Key::Enter | Key::Space => self.choose_csv_separator(lit),
                    Key::Escape | Key::Tab => self.csv_menu = None,
                    _ => return None,
                }
                return Some(None);
            }
            return None;
        }
        if self.lang_menu.is_some() {
            return self.language_menu_input(e);
        }
        self.encoding_menu_input(e)
    }

    fn encoding_menu_input(&mut self, e: &egui::Event) -> Option<Option<Action>> {
        let lit = self.enc_menu?;
        let rows = encoding::ALL.len() + 1;
        match e {
            egui::Event::Key { key, pressed: true, .. } => match key {
                Key::ArrowDown => self.enc_menu = Some((lit + 1) % rows),
                Key::ArrowUp => self.enc_menu = Some((lit + rows - 1) % rows),
                Key::Home | Key::PageUp => self.enc_menu = Some(0),
                Key::End | Key::PageDown => self.enc_menu = Some(rows - 1),
                Key::Enter | Key::Space => self.choose_encoding(lit),
                Key::Escape | Key::E | Key::Tab => self.enc_menu = None,
                _ => return None,
            },
            egui::Event::Text(_) => {}
            _ => return None,
        }
        Some(None)
    }

    fn language_menu_input(&mut self, e: &egui::Event) -> Option<Option<Action>> {
        let lit = self.lang_menu?;
        let matches = language_matches(self.lang_query.text());
        let rows = matches.len();
        match e {
            egui::Event::Key { key, pressed: true, modifiers, .. } => match key {
                Key::ArrowDown | Key::ArrowUp | Key::PageUp | Key::PageDown if modifiers.is_none() => {
                    if rows == 0 {
                        return Some(None);
                    }
                    let next = match key {
                        Key::ArrowDown => (lit + 1).min(rows - 1),
                        Key::ArrowUp => lit.saturating_sub(1),
                        Key::PageDown => (lit + 9).min(rows - 1),
                        Key::PageUp => lit.saturating_sub(9),
                        _ => unreachable!(),
                    };
                    self.lang_menu = Some(next);
                    self.lang_follow = true;
                }
                Key::Enter if modifiers.is_none() => {
                    if let Some(&index) = matches.get(lit) {
                        self.choose_language(index);
                    }
                }
                Key::Escape | Key::Tab if modifiers.is_none() => self.lang_menu = None,
                _ => match edit_key(&mut self.lang_query, *key, *modifiers) {
                    Some(true) => {
                        self.lang_menu = Some(0);
                        self.lang_follow = true;
                    }
                    Some(false) => {}
                    None if modifiers.command || modifiers.alt => return None,
                    None => {}
                },
            },
            egui::Event::Text(text) | egui::Event::Paste(text) => {
                if !(self.lang_shortcut && matches!(e, egui::Event::Text(_)) && (text == "l" || text == "L")) {
                    self.lang_query.insert(text.lines().next().unwrap_or(""));
                    self.lang_menu = Some(0);
                    self.lang_follow = true;
                }
            }
            egui::Event::Copy => {
                if let Some(text) = self.lang_query.selected_text() {
                    self.ctx.copy_text(text.to_owned());
                }
            }
            egui::Event::Cut => {
                if let Some(text) = self.lang_query.cut() {
                    self.ctx.copy_text(text);
                    self.lang_menu = Some(0);
                    self.lang_follow = true;
                }
            }
            _ => return None,
        }
        Some(None)
    }

    /// Row `i` of the encoding menu: 0 is Automatic.
    fn choose_encoding(&mut self, i: usize) {
        self.encoding = i.checked_sub(1).map(|k| encoding::ALL[k]);
        self.enc_menu = None;
        self.say(match self.encoding {
            Some(e) => format!("Read as {} (for the files that follow too)", e.label()),
            None => "The encoding is detected again".to_owned(),
        });
    }

    /// E: opens the encoding menu (in Text).
    fn open_encoding_menu(&mut self) {
        if !matches!(self.mode, Mode::Text | Mode::Table) || self.shown.is_none() {
            return;
        }
        self.lang_menu = None;
        self.csv_menu = None;
        let lit = self.encoding.and_then(|e| encoding::ALL.iter().position(|a| *a == e)).map_or(0, |k| k + 1);
        self.enc_menu = Some(lit);
    }

    fn choose_language(&mut self, i: usize) {
        self.language = match i {
            0 => None,
            1 => Some("plaintext".to_owned()),
            k => viewer_languages().get(k - 2).cloned(),
        };
        self.lang_menu = None;
        let label = self.language.as_deref().map_or_else(
            || "Automatic".to_owned(),
            language_label,
        );
        self.say(format!("Highlight as {label}"));
    }

    /// L: opens the language menu (in Text).
    fn open_language_menu(&mut self) {
        if self.mode != Mode::Text || self.shown.is_none() {
            return;
        }
        self.enc_menu = None;
        let lit = match self.language.as_deref() {
            None => 0,
            Some("plaintext") => 1,
            Some(language) => viewer_languages()
                .iter()
                .position(|available| available == language)
                .map_or(0, |k| k + 2),
        };
        self.lang_menu = Some(lit);
        self.lang_query = LineEdit::new("");
        self.lang_follow = true;
        self.lang_shortcut = false;
    }

    /// The encoding menu, above its button.
    fn encoding_menu(&mut self, ctx: &egui::Context, theme: &Theme, detected: Encoding) {
        let Some(lit) = self.enc_menu else { return };
        const W: f32 = 290.0;
        const ROW: f32 = 26.0;
        let screen = ctx.viewport_rect();
        let x = (self.enc_button.left() - 6.0).min(screen.right() - W - 8.0).max(screen.left() + 8.0);
        let mut chosen = None;
        let mut hovered = None;
        let area = egui::Area::new(egui::Id::unique(("xcmd-viewer-encodings", self.uid)))
            .order(egui::Order::Foreground)
            // Above its button, in the footer.
            .pivot(Align2::LEFT_BOTTOM)
            .fixed_pos(pos2(x, self.enc_button.top() - 2.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).fill(theme.raised).corner_radius(10).inner_margin(egui::Margin::same(6)).show(ui, |ui| {
                    ui.set_width(W - 12.0);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let current = self.encoding;
                    let items = std::iter::once(None).chain(encoding::ALL.iter().copied().map(Some));
                    for (i, e) in items.enumerate() {
                        let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
                        if resp.hovered() {
                            hovered = Some(i);
                        }
                        if i == lit {
                            self.menu_node = Some(resp.id);
                        }
                        if i == lit {
                            theme.fill(ui.painter(), r, 6.0, theme.selection);
                        } else if resp.hovered() {
                            ui.painter().rect_filled(r, 6.0, theme.hover);
                        }
                        if e == current {
                            let c = pos2(r.left() + 12.0, r.center().y);
                            let stroke = Stroke::new(1.6_f32, theme.text);
                            ui.painter().line_segment([c + vec2(-4.0, 0.0), c + vec2(-1.0, 3.5)], stroke);
                            ui.painter().line_segment([c + vec2(-1.0, 3.5), c + vec2(5.0, -4.0)], stroke);
                        }
                        let (name, about) = match e {
                            None => ("Automatic".to_owned(), format!("detected: {}", detected.label())),
                            Some(e) => (e.label().to_owned(), e.description().to_owned()),
                        };
                        let font = FontId::proportional(13.5);
                        ui.ctx().accesskit_node_builder(resp.id, |b| {
                            b.set_role(egui::accesskit::Role::MenuItemRadio);
                            b.set_label(format!("{name}, {about}"));
                            set_toggled(b, if e == current { egui::accesskit::Toggled::True } else { egui::accesskit::Toggled::False });
                            b.set_bounds(ak(r));
                            b.add_action(egui::accesskit::Action::Click);
                        });
                        let w = ui.painter().text(pos2(r.left() + 26.0, r.center().y), Align2::LEFT_CENTER, name, font, theme.text).width();
                        ui.painter().text(pos2(r.left() + 34.0 + w, r.center().y), Align2::LEFT_CENTER, about, FontId::proportional(12.0), theme.faint);
                        if resp.clicked() {
                            chosen = Some(i);
                        }
                    }
                });
            });
        if let Some(i) = hovered {
            if ctx.input(|i| i.pointer.delta() != Vec2::ZERO) {
                self.enc_menu = Some(i);
            }
        }
        if let Some(i) = chosen {
            self.choose_encoding(i);
        } else if ctx.input(|i| i.pointer.any_pressed())
            && !area.response.rect.contains(ctx.input(|i| i.pointer.interact_pos()).unwrap_or_default())
            && !self.enc_button.contains(ctx.input(|i| i.pointer.interact_pos()).unwrap_or_default())
        {
            // A click elsewhere closes it.
            self.enc_menu = None;
        }
    }

    /// The language menu, above its button.
    fn language_menu(&mut self, ctx: &egui::Context, theme: &Theme) {
        let Some(lit) = self.lang_menu else { return };
        const W: f32 = 300.0;
        const ROW: f32 = 26.0;
        let screen = ctx.viewport_rect();
        let x = (self.lang_button.left() - 6.0).min(screen.right() - W - 8.0).max(screen.left() + 8.0);
        let mut chosen = None;
        let mut hovered = None;
        self.lang_shortcut = false;
        let languages = viewer_languages();
        let area = egui::Area::new(egui::Id::unique(("xcmd-viewer-languages", self.uid)))
            .order(egui::Order::Foreground)
            .pivot(Align2::LEFT_BOTTOM)
            .fixed_pos(pos2(x, self.lang_button.top() - 2.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).fill(theme.raised).corner_radius(10).inner_margin(egui::Margin::same(6)).show(ui, |ui| {
                    ui.set_width(W - 12.0);
                    let search_id = egui::Id::unique(("xcmd-viewer-language-search", self.uid));
                    let (field, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
                    let search = ui.interact(field, search_id, Sense::click_and_drag());
                    if search.hovered() {
                        ctx.set_cursor_icon(CursorIcon::Text);
                    }
                    let painter = ui.painter().clone();
                    painter.rect(field, 5.0, theme.raised, Stroke::new(1.0, theme.border), egui::StrokeKind::Inside);
                    let text_x = field.left() + 8.0;
                    let max_w = field.width() - 16.0;
                    crate::panel::field_mouse(ui, &search, &mut self.lang_query, text_x, max_w);
                    ctx.accesskit_node_builder(search_id, |b| {
                        b.set_role(egui::accesskit::Role::TextInput);
                        b.set_label("Search highlighting languages");
                        b.set_placeholder("Search languages...");
                        b.set_value(self.lang_query.text().to_owned());
                        b.set_bounds(ak(field));
                    });
                    if self.lang_query.is_empty() {
                        painter.text(pos2(text_x, field.center().y), Align2::LEFT_CENTER, "Search languages...", FontId::proportional(13.5), theme.faint);
                    }
                    crate::panel::draw_line_edit(ui, &painter, &self.lang_query, text_x, max_w, field, theme.text, self.focused, theme);
                    ui.add_space(4.0);
                    let matches = language_matches(self.lang_query.text());
                    let lit = self.lang_menu.unwrap_or(lit).min(matches.len().saturating_sub(1));
                    let status = matches.get(lit).map_or_else(
                        || "No matching languages".to_owned(),
                        |&index| {
                            let name = match index {
                                0 => "Automatic".to_owned(),
                                1 => "Plain Text".to_owned(),
                                k => language_label(&languages[k - 2]),
                            };
                            format!("{name}, {} of {}", lit + 1, matches.len())
                        },
                    );
                    announce(ctx, egui::Id::unique(("xcmd-viewer-language-status", self.uid)), &status);
                    if matches.is_empty() {
                        ui.label(egui::RichText::new("No matching languages").color(theme.muted));
                    }
                    let follow = std::mem::take(&mut self.lang_follow);
                    egui::ScrollArea::vertical()
                        .id_salt("xcmd-viewer-language-list")
                        .max_height((screen.height() - FOOTER_H - 70.0).clamp(ROW * 3.0, ROW * 10.0))
                        .show_autoscroll(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            for (i, &index) in matches.iter().enumerate() {
                                let current = match index {
                                    0 => self.language.is_none(),
                                    1 => self.language.as_deref() == Some("plaintext"),
                                    k => self.language.as_deref() == languages.get(k - 2).map(String::as_str),
                                };
                                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
                                if resp.hovered() {
                                    hovered = Some(i);
                                }
                                if i == lit && follow {
                                    resp.scroll_to_me(None);
                                }
                                if i == lit {
                                    theme.fill(ui.painter(), r, 6.0, theme.selection);
                                } else if resp.hovered() {
                                    ui.painter().rect_filled(r, 6.0, theme.hover);
                                }
                                if current {
                                    let c = pos2(r.left() + 12.0, r.center().y);
                                    let stroke = Stroke::new(1.6_f32, theme.text);
                                    ui.painter().line_segment([c + vec2(-4.0, 0.0), c + vec2(-1.0, 3.5)], stroke);
                                    ui.painter().line_segment([c + vec2(-1.0, 3.5), c + vec2(5.0, -4.0)], stroke);
                                }
                                let (name, about) = match index {
                                    0 => ("Automatic".to_owned(), "detect from name or first line".to_owned()),
                                    1 => ("Plain Text".to_owned(), "no highlighting".to_owned()),
                                    k => (language_label(&languages[k - 2]), String::new()),
                                };
                                ui.ctx().accesskit_node_builder(resp.id, |b| {
                                    b.set_role(egui::accesskit::Role::MenuItemRadio);
                                    b.set_label(if about.is_empty() { name.clone() } else { format!("{name}, {about}") });
                                    set_toggled(b, if current { egui::accesskit::Toggled::True } else { egui::accesskit::Toggled::False });
                                    b.set_bounds(ak(r));
                                    b.add_action(egui::accesskit::Action::Click);
                                });
                                let font = FontId::proportional(13.5);
                                let w = ui.painter().text(pos2(r.left() + 26.0, r.center().y), Align2::LEFT_CENTER, name, font, theme.text).width();
                                if !about.is_empty() {
                                    ui.painter().text(pos2(r.left() + 34.0 + w, r.center().y), Align2::LEFT_CENTER, about, FontId::proportional(12.0), theme.faint);
                                }
                                if resp.clicked() {
                                    chosen = Some(index);
                                }
                            }
                        });
                });
            });
        if let Some(i) = hovered {
            if ctx.input(|i| i.pointer.delta() != Vec2::ZERO) {
                self.lang_menu = Some(i);
            }
        }
        if let Some(i) = chosen {
            self.choose_language(i);
        } else if ctx.input(|i| i.pointer.any_pressed())
            && !area.response.rect.contains(ctx.input(|i| i.pointer.interact_pos()).unwrap_or_default())
            && !self.lang_button.contains(ctx.input(|i| i.pointer.interact_pos()).unwrap_or_default())
        {
            self.lang_menu = None;
        }
    }

    /// Ctrl+G: the Go to bar (in place of the search bar, while it is open).
    fn open_goto(&mut self) {
        if matches!(self.mode, Mode::Image | Mode::Table) {
            return self.say("Go to works in Text and Hex (1, 2)");
        }
        self.goto = Some(GoTo { edit: LineEdit::new(""), running: None, status: None });
    }

    fn close_goto(&mut self) {
        if self.goto.as_ref().is_some_and(|g| g.running.is_some()) {
            if let Some(s) = &self.searcher {
                s.stop();
            }
        }
        self.goto = None;
    }

    /// Input while the Go to bar is open: it has the keyboard.
    fn goto_input(&mut self, e: &egui::Event) -> Option<Option<Action>> {
        let g = self.goto.as_mut()?;
        match e {
            egui::Event::Key { key, pressed: true, modifiers: m, .. } => match key {
                Key::Enter => self.ops.push(Op::Go),
                Key::Escape => self.close_goto(),
                Key::G if m.command => self.close_goto(),
                _ => match edit_key(&mut g.edit, *key, *m) {
                    Some(changed) => {
                        if changed {
                            g.status = None;
                        }
                    }
                    // Ctrl+P and the like stay the app's.
                    None if m.command || m.alt => return None,
                    None => {}
                },
            },
            egui::Event::Text(t) | egui::Event::Paste(t) => {
                let line: String = t.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()).collect();
                g.edit.insert(&line);
                g.status = None;
            }
            egui::Event::Copy => {
                if let Some(t) = g.edit.selected_text() {
                    self.ctx.copy_text(t.to_owned());
                }
            }
            egui::Event::Cut => {
                if let Some(t) = g.edit.cut() {
                    self.ctx.copy_text(t);
                }
            }
            _ => return None,
        }
        Some(None)
    }

    /// Goes where the Go to bar says (see `Op::Go`).
    fn start_goto(&mut self, view: &Arc<FileView>, doc: &Doc) {
        let hex = self.mode == Mode::Hex;
        let len = doc.len();
        let Some(g) = self.goto.as_mut() else { return };
        let place = match goto::parse(g.edit.text(), hex) {
            Ok(p) => p,
            Err(why) => {
                g.status = Some((why.to_owned(), true));
                return;
            }
        };
        let at = match place {
            goto::Place::Offset(o) if o >= len.max(1) => {
                g.status = Some((format!("The file has {} bytes ({:X} is the last offset)", grouped(len), len.saturating_sub(1)), true));
                return;
            }
            goto::Place::Offset(o) => Some((o, false)),
            goto::Place::Percent(p) => Some(((len as f64 * p / 100.0) as u64, !hex)),
            goto::Place::Line(1) => Some((0, true)),
            goto::Place::Line(_) => None,
        };
        if let Some((offset, line_start)) = at {
            self.ops.push(Op::GoTo(offset.min(len.saturating_sub(1)), line_start));
            self.goto = None;
            return;
        }
        let goto::Place::Line(target) = place else { return };
        // Counted from what has been read: often nothing is left to count.
        let (from, line) = doc.count_start(target);
        let own = self.ctx.clone();
        let searcher = self.searcher.get_or_insert_with(|| Searcher::new(Arc::new(move || own.request_repaint_of(egui::ViewportId::ROOT))));
        let (opened, counted) = (view.clone(), view.clone());
        let open: find::Open = Box::new(move || opened.open_source());
        let on_chunk: find::OnChunk = Box::new(move |at, data| {
            if let FileState::Open { doc, .. } = &mut *counted.state() {
                doc.count_range(at, data);
            }
        });
        let task = Task::Line { encoding: doc.encoding(), from, line, target };
        g.running = Some((searcher.run(open, task, on_chunk), len));
        g.status = None;
    }

    /// Counting to a line ended: the cursor goes there.
    fn poll_goto(&mut self, ctx: &egui::Context) {
        let Some(g) = self.goto.as_mut() else { return };
        let Some((running, of)) = &g.running else { return };
        let of = *of;
        let result = match running.rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => {
                let done = running.searched.load(std::sync::atomic::Ordering::Relaxed);
                if done > 0 && of > 0 {
                    g.status = Some((format!("Counting lines…  {}%", (done * 100 / of).min(99)), false));
                }
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(TryRecvError::Disconnected) => Err(io::Error::new(io::ErrorKind::Interrupted, "")),
        };
        g.running = None;
        let target = goto::parse(g.edit.text(), false).ok();
        match result {
            Ok(Outcome::Line(at, line)) => {
                self.ops.push(Op::GoTo(at, true));
                if let Some(goto::Place::Line(t)) = target {
                    if line < t {
                        self.say(format!("The file has {} lines", grouped(line)));
                    }
                }
                self.goto = None;
            }
            Ok(Outcome::Found(_)) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => g.status = Some((e.to_string(), true)),
        }
    }

    /// The Go to bar: the field, what to type, ✕.
    fn goto_bar(&mut self, ui: &mut Ui, bar: Rect, look: &Look<'_>) {
        let theme = look.theme;
        let id = egui::Id::unique(("xcmd-viewer-goto", self.uid));
        let hex = self.mode == Mode::Hex;
        let Some(g) = self.goto.as_mut() else { return };
        let painter = ui.painter().clone();
        let y = bar.center().y;
        painter.text(pos2(bar.left() + 10.0, y), Align2::LEFT_CENTER, "Go to", FontId::proportional(13.0), theme.muted);
        let left = bar.left() + 56.0;
        let field = Rect::from_min_max(pos2(left, bar.top() + 3.0), pos2(left + (bar.width() * 0.35).clamp(120.0, 260.0), bar.bottom() - 3.0));
        let typing = look.focused;
        let border = if typing { Stroke::new(1.5_f32, theme.accent) } else { Stroke::new(1.0_f32, theme.border) };
        painter.rect(field, 5.0, theme.raised, border, egui::StrokeKind::Inside);
        let text_x = field.left() + 8.0;
        let max_w = field.width() - 16.0;
        let resp = ui.interact(field, id.with("field"), Sense::click_and_drag());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::Text);
        }
        crate::panel::field_mouse(ui, &resp, &mut g.edit, text_x, max_w);
        {
            let hint = if hex { "Offset (hex), or 50%" } else { "Line, 0x offset, or 50%" };
            let value = g.edit.text().to_owned();
            ui.ctx().accesskit_node_builder(id.with("field"), |b| {
                b.set_role(egui::accesskit::Role::TextInput);
                b.set_label("Go to");
                b.set_placeholder(hint);
                b.set_value(value);
                b.set_bounds(ak(field));
            });
        }
        if g.edit.is_empty() {
            let hint = if hex { "Offset (hex), or 50%" } else { "Line, 0x offset, or 50%" };
            painter.text(pos2(text_x, y), Align2::LEFT_CENTER, hint, FontId::proportional(13.5), theme.faint);
        }
        let bad = g.status.as_ref().is_some_and(|(_, bad)| *bad);
        let color = if bad && !g.edit.is_empty() { theme.error } else { theme.text };
        crate::panel::draw_line_edit(ui, &painter, &g.edit, text_x, max_w, field, color, typing, theme);
        let close_r = Rect::from_min_size(pos2(bar.right() - 30.0, y - 10.0), vec2(24.0, 20.0));
        let close = ui.interact(close_r, id.with("close"), Sense::click());
        ak_button(ui.ctx(), id.with("close"), close_r, "Close (Esc)", Ak::Button, true);
        if close.hovered() {
            painter.rect_filled(close_r, 5.0, theme.hover);
        }
        cross(&painter, close_r.center(), theme.muted);
        if let Some((t, _)) = &g.status {
            announce(ui.ctx(), id.with("status"), t);
        }
        let (text, bad) = match &g.status {
            Some((t, bad)) => (t.as_str(), *bad),
            None => ("Enter: go there · Esc: close", false),
        };
        let w = (close_r.left() - field.right() - 20.0).max(10.0);
        let galley = crate::panel::elide_end(ui, text, FontId::proportional(12.5), if bad { theme.error } else { theme.faint }, w);
        painter.galley(pos2(field.right() + 12.0, y - galley.size().y / 2.0), galley, theme.muted);
        if close.on_hover_text("Close (Esc)").clicked() {
            self.close_goto();
        }
    }

    /// A key while typing in the search field.
    fn find_key(&mut self, key: Key, m: Modifiers) -> Option<Option<Action>> {
        let dir = if m.shift { Direction::Backward } else { Direction::Forward };
        match key {
            Key::Enter | Key::F3 if !m.command => self.ops.push(Op::Find(dir, false)),
            Key::ArrowDown if !m.command => self.ops.push(Op::Find(Direction::Forward, false)),
            Key::ArrowUp if !m.command => self.ops.push(Op::Find(Direction::Backward, false)),
            Key::Escape => self.close_find(),
            // Tab: the keyboard to the text, the bar staying.
            Key::Tab => {
                if let Some(f) = &mut self.find {
                    f.typing = false;
                }
            }
            // Alt+C: Match case; Alt+W: whole words; Alt+R: a regular
            // expression (as in Find files).
            Key::C | Key::W | Key::R if m.alt && !m.command => {
                self.untype(match key {
                    Key::C => 'c',
                    Key::W => 'w',
                    _ => 'r',
                });
                if let Some(f) = &mut self.find {
                    match key {
                        Key::C => f.match_case = !f.match_case,
                        Key::W => f.whole_words = !f.whole_words,
                        _ => f.regex = !f.regex,
                    }
                }
                self.restart_find();
            }
            _ => {
                let mut handled = false;
                self.edit_find(|e| {
                    let changed = edit_key(e, key, m);
                    handled = changed.is_some();
                    changed == Some(true)
                });
                // Ctrl+P and the like stay the app's.
                if !handled && (m.command || m.alt) {
                    return None;
                }
            }
        }
        Some(None)
    }

    /// The letter of an Alt shortcut, if it came as text just before the
    /// key (in this frame): out of the search field again.
    fn untype(&mut self, letter: char) {
        let Some((typed, before)) = self.just_typed.take() else { return };
        let mut chars = typed.chars();
        if chars.next().is_some_and(|c| c.eq_ignore_ascii_case(&letter)) && chars.next().is_none() {
            if let Some(f) = &mut self.find {
                let changed = f.edit.text() != before.text();
                f.edit = before;
                if changed {
                    self.restart_find();
                }
            }
        }
    }

    /// Starts searching (see `Op::Find`).
    fn start_find(&mut self, view: &Arc<FileView>, doc: &Doc, dir: Direction, from_origin: bool) {
        let mode = self.mode;
        let (s, e) = self.selection();
        let caret = self.caret;
        let Some(f) = self.find.as_mut() else { return };
        let text = f.edit.text().to_owned();
        if text.is_empty() {
            return;
        }
        // In Hex, hex digits are bytes (and a regular expression is matched
        // against bytes); anything else is text.
        let bytes = if mode == Mode::Hex && !f.regex { find::parse_hex(&text) } else { None };
        // Whole words: as a regular expression, `\b` at each end (bytes
        // have no words).
        let words = f.whole_words && bytes.is_none();
        let key: FindKey = (text, f.match_case, f.regex, words, mode == Mode::Hex, doc.encoding());
        let needle = match &f.needle {
            Some((k, n)) if *k == key => n.clone(),
            _ => {
                let text = &key.0;
                let made = if f.regex || words {
                    let encoding = (mode != Mode::Hex).then(|| doc.encoding());
                    let source = if f.regex { text.clone() } else { find::escape(text) };
                    let source = if words { format!(r"\b(?:{source})\b") } else { source };
                    find::Regex::new(&source, encoding, f.match_case).map(Pattern::Regex)
                } else {
                    match &bytes {
                        Some(b) => Needle::bytes(b),
                        None => Needle::text(text, doc.encoding(), f.match_case),
                    }
                    .map(Pattern::Plain)
                    .ok_or_else(|| format!("Can't be in {} text", doc.encoding().label()))
                };
                let n = match made {
                    Ok(n) => Arc::new(n),
                    Err(why) => {
                        f.status = Some((why, true));
                        f.needle = None;
                        return;
                    }
                };
                f.needle = Some((key, n.clone()));
                n
            }
        };
        let from = match dir {
            Direction::Forward if from_origin => f.origin,
            // Past the match shown (overlapping matches too).
            Direction::Forward if s < e => s + 1,
            Direction::Backward if s < e => s,
            _ => caret,
        };
        let own = self.ctx.clone();
        let searcher = self.searcher.get_or_insert_with(|| Searcher::new(Arc::new(move || own.request_repaint_of(egui::ViewportId::ROOT))));
        let (opened, counted) = (view.clone(), view.clone());
        let open: find::Open = Box::new(move || opened.open_source());
        // What the search reads counts the lines it holds.
        let on_chunk: find::OnChunk = Box::new(move |at, data| {
            if let FileState::Open { doc, .. } = &mut *counted.state() {
                doc.count_range(at, data);
            }
        });
        f.running = Some((searcher.start(open, needle, from, dir, on_chunk), dir, doc.len()));
        f.status = None;
    }

    /// A search that ended: its match is selected.
    fn poll_find(&mut self, ctx: &egui::Context) {
        let Some(f) = self.find.as_mut() else { return };
        let Some((running, dir, of)) = &f.running else { return };
        let (dir, of) = (*dir, *of);
        let result = match running.rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => {
                let done = running.searched.load(std::sync::atomic::Ordering::Relaxed);
                if done > 0 && of > 0 {
                    f.status = Some((format!("Searching…  {}%", (done * 100 / of).min(99)), false));
                }
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(TryRecvError::Disconnected) => Err(io::Error::new(io::ErrorKind::Interrupted, "")),
        };
        f.running = None;
        let result = result.map(|o| match o {
            Outcome::Found(f) => f,
            Outcome::Line(..) => None,
        });
        match result {
            Ok(Some(found)) => {
                f.origin = found.start;
                f.status = found.wrapped.then(|| {
                    let from = if dir == Direction::Forward { "On from the start" } else { "On from the end" };
                    (from.to_owned(), false)
                });
                f.current = Some((found.start, found.end));
                (self.anchor, self.caret) = (found.start, found.end);
                self.in_chars = false;
                self.goal = None;
                self.reveal = true;
            }
            Ok(None) => f.status = Some(("Not found".to_owned(), true)),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => f.status = Some((e.to_string(), true)),
        }
    }

    /// The selection, if it is the match found last (it is outlined).
    fn current_match(&self) -> Option<(u64, u64)> {
        let m = self.find.as_ref()?.current?;
        (self.selection() == m).then_some(m)
    }

    /// The matches of the search text in `from..` (what is read of the
    /// next few blocks), to mark them on screen.
    fn marks(&self, doc: &mut Doc, from: u64, max: u64) -> Vec<(u64, u64)> {
        let Some((_, pattern)) = self.find.as_ref().and_then(|f| f.needle.as_ref()) else { return Vec::new() };
        let limit = from.saturating_add(max).min(doc.len());
        let mut to = from;
        while to < limit && doc.is_cached(Doc::block_of(to)) {
            to = (Doc::block_of(to) + 1) * BLOCK as u64;
        }
        let to = to.min(limit);
        let Ok(bytes) = doc.bytes(from, to) else { return Vec::new() };
        pattern.find_all(&bytes, from)
    }

    /// A key, while the viewer has the keyboard. `None`: not one of its keys.
    pub fn key(&mut self, key: Key, m: Modifiers, in_window: bool) -> Option<Option<Action>> {
        if m.alt {
            return None;
        }
        // A key ends scrolling by the middle button; Esc does only that.
        if self.autoscroll.take().is_some() && key == Key::Escape {
            return Some(None);
        }
        if self.mode == Mode::Table {
            if let Some(table) = &mut self.csv {
                let event = egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: m };
                if let Some(action) = table.grid.input(&self.ctx, &event, in_window) {
                    return Some(action);
                }
            }
            if matches!(key, Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight |
                Key::PageUp | Key::PageDown | Key::Home | Key::End | Key::Space) {
                return Some(None);
            }
        }
        let ext = m.shift;
        let mv = |motion| Some(Op::Move(motion, ext));
        if self.mode == Mode::Image && !m.command {
            let zoom = match key {
                Key::Plus | Key::Equals => Some(Zoom::In),
                Key::Minus => Some(Zoom::Out),
                Key::Num0 => Some(Zoom::Fit),
                Key::Z if !ext => Some(Zoom::Actual),
                _ => None,
            };
            if let Some(z) = zoom {
                self.ops.push(Op::Zoom(z));
                return Some(None);
            }
        }
        let op = if m.command {
            match key {
                Key::Home => mv(Motion::Start),
                Key::End => mv(Motion::End),
                Key::A if !ext => Some(Op::SelectAll),
                Key::ArrowLeft => mv(Motion::WordLeft),
                Key::ArrowRight => mv(Motion::WordRight),
                // Scroll without moving the cursor.
                Key::ArrowUp if !ext => Some(Op::Lines(-1)),
                Key::ArrowDown if !ext => Some(Op::Lines(1)),
                _ => return None,
            }
        } else {
            match key {
                Key::ArrowLeft => mv(Motion::Left),
                Key::ArrowRight => mv(Motion::Right),
                Key::ArrowUp => mv(Motion::Up),
                Key::ArrowDown => mv(Motion::Down),
                Key::PageUp => mv(Motion::PageUp),
                Key::PageDown => mv(Motion::PageDown),
                Key::Space if !ext => mv(Motion::PageDown),
                Key::Home => mv(Motion::LineStart),
                Key::End => mv(Motion::LineEnd),
                Key::F3 if ext && !in_window => return Some(Some(Action::Close)),
                _ if ext => return None,
                Key::Num1 | Key::T => {
                    self.set_mode(Mode::Text, self.shown_kind());
                    None
                }
                Key::Num2 | Key::H => {
                    self.set_mode(Mode::Hex, self.shown_kind());
                    None
                }
                Key::Num3 | Key::I => {
                    self.set_mode(Mode::Image, self.shown_kind());
                    None
                }
                Key::W => {
                    self.toggle_wrap();
                    None
                }
                Key::F => {
                    self.toggle_format(self.format_kind.is_some());
                    None
                }
                Key::E => {
                    self.open_encoding_menu();
                    None
                }
                Key::L => {
                    self.open_language_menu();
                    self.lang_shortcut = self.lang_menu.is_some();
                    None
                }
                Key::Enter if self.request_archive() => None,
                // Esc drops the selection first.
                Key::Escape if self.caret != self.anchor => {
                    self.anchor = self.caret;
                    None
                }
                Key::Escape => return Some(Some(Action::Close)),
                Key::F3 if in_window => return Some(Some(Action::Close)),
                Key::F3 => return Some(Some(Action::PopOut)),
                Key::Tab if !in_window => return Some(Some(Action::ToList)),
                _ => return None,
            }
        };
        self.ops.extend(op);
        Some(None)
    }

    /// A copy that was read goes to the clipboard.
    fn finish_copy(&mut self, ctx: &egui::Context) {
        let Some(c) = &self.copying else { return };
        let result = match c.rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(io::Error::other("the viewer stopped")),
        };
        let c = self.copying.take().expect("copying");
        match result {
            Ok(bytes) => {
                let text = if c.hex {
                    bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
                } else {
                    c.encoding.decode(&bytes[c.skip.min(bytes.len())..])
                };
                ctx.copy_text(text);
                let what = fmt::size(bytes.len() as u64);
                self.say(if c.cut { format!("Copied the first {what}") } else { format!("Copied {what}") });
            }
            Err(e) => self.say(format!("Couldn't copy: {e}")),
        }
    }

    /// Starts copying the selection.
    fn start_copy(&mut self, view: &Arc<FileView>, doc: &Doc, detected: &Detected) {
        let (s, e) = self.selection();
        if s == e {
            return self.say("Nothing is selected");
        }
        let hex = self.mode == Mode::Hex && !self.in_chars;
        let skip = if s == 0 && !hex { detected.bom } else { 0 };
        let rx = self.loader.read(view, s, e);
        self.copying = Some(Copying { rx, hex, encoding: doc.encoding(), skip, cut: e - s > MAX_READ });
    }

    fn toggle_wrap(&mut self) {
        self.wrap = !self.wrap;
        self.top.sub = 0;
        self.hscroll = 0;
    }

    fn toggle_format(&mut self, supported: bool) {
        if self.mode == Mode::Text && supported {
            self.format = !self.format;
            self.top.sub = 0;
            self.hscroll = 0;
        }
    }

    fn wait_for_text(&mut self, error: TextError, want: &mut Vec<u64>) {
        match error {
            TextError::Read(m) => want.push(m.0),
            TextError::Pending => self.format_waiting = true,
        }
    }

    fn detect_format(&mut self, view: &Arc<FileView>, doc: &mut Doc, version: u64, change: Change) {
        let source = (Arc::as_ptr(view) as usize, version, doc.encoding(), self.shown_name());
        if self.format_source.as_ref() == Some(&source) { return; }
        let same_prefix = change == Change::Grew && self.format_source.as_ref()
            .is_some_and(|old| (old.0, old.2, &old.3) == (source.0, source.2, &source.3));
        if same_prefix { self.format_source = Some(source); return; }
        self.format_kind = highlight::language_of_name(&source.3).as_deref().and_then(FormatKind::language);
        self.format_source = None;
        if self.format_kind.is_some() {
            self.format_source = Some(source);
        } else if let Ok(bytes) = doc.bytes(0, doc.len().min(512)) {
            let head = doc.encoding().decode(&bytes);
            let head = head.trim_start_matches('\u{FEFF}').trim_start();
            if head.starts_with("<?xml") { self.format_kind = Some(FormatKind::Xml); }
            else if head.get(..14).is_some_and(|s| s.eq_ignore_ascii_case("<!doctype html"))
                || head.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("<html"))
            { self.format_kind = Some(FormatKind::Html); }
            else if head.starts_with(['{', '[']) { self.format_kind = Some(FormatKind::Json); }
            self.format_source = Some(source);
        }
    }

    /// Draws the viewer in all of `ui`'s available space.
    pub fn show(&mut self, ui: &mut Ui, look: Look<'_>) -> Vec<Action> {
        let theme = look.theme;
        let mut actions = Vec::new();
        // In a window in the background, it isn't (it is drawn inactive).
        self.focused = look.focused && ui.input(|i| i.focused);
        self.body_node = None;
        self.menu_node = None;
        self.promote(ui.ctx());
        self.finish_copy(ui.ctx());
        // Enter on an archive: the app opens it next frame. (Not asked for
        // where keys are handled: egui's input is locked there.)
        if self.archive_request {
            ui.ctx().request_repaint();
        }
        let outer = ui.available_rect_before_wrap();
        ui.allocate_rect(outer, Sense::hover());
        let over = ui.rect_contains_pointer(outer);
        if over && ui.input(|i| i.pointer.any_pressed()) {
            actions.push(Action::Focus);
        }
        let painter = ui.painter().clone();
        if look.in_window {
            painter.rect_filled(outer, 0.0, theme.panel);
        } else if !look.joined {
            let border = if look.focused { theme.border_active } else { theme.border };
            crate::panel::outline(&painter, outer, look.attached, theme.panel, Stroke::new(1.0_f32, border));
        }

        let header = Rect::from_min_size(outer.min, vec2(outer.width(), HEADER_H));
        let footer = Rect::from_min_max(pos2(outer.left(), outer.bottom() - FOOTER_H), outer.max);
        painter.hline(outer.left() + 1.0..=outer.right() - 1.0, header.bottom(), Stroke::new(1.0_f32, theme.border));
        painter.hline(outer.left() + 1.0..=outer.right() - 1.0, footer.top(), Stroke::new(1.0_f32, theme.border));
        let mut body = Rect::from_min_max(pos2(outer.left() + 1.0, header.bottom() + 1.0), pos2(outer.right() - 1.0, footer.top() - 1.0));
        let bar = (self.find.is_some() || self.goto.is_some()).then(|| {
            let bar = Rect::from_min_max(pos2(body.left(), body.bottom() - FIND_H), body.max);
            body.max.y = bar.top() - 1.0;
            painter.hline(outer.left() + 1.0..=outer.right() - 1.0, bar.top() - 0.5, Stroke::new(1.0_f32, theme.border));
            bar
        });
        // A click in the text takes the keyboard from the search field.
        if ui.input(|i| i.pointer.any_pressed()) && ui.rect_contains_pointer(body) {
            if let Some(f) = &mut self.find {
                f.typing = false;
            }
        }

        let file = self.shown.clone();
        let detected = file.as_ref().and_then(|v| match &*v.state() {
            FileState::Open { detected, .. } => Some(*detected),
            _ => None,
        });
        if let (Some(d), false) = (detected, self.mode_set) {
            self.mode = match (self.force_mode.take(), self.chosen) {
                (Some(mode), _) => mode,
                (None, Some((kind, mode))) if kind == (d.kind, d.image.is_some()) && (mode != Mode::Table || self.is_csv()) => mode,
                (None, _) if self.is_csv() && d.kind == Kind::Text => Mode::Table,
                (None, _) if d.image.is_some() => Mode::Image,
                (None, _) if d.kind == Kind::Text => Mode::Text,
                (None, _) => Mode::Hex,
            };
            self.mode_set = true;
            if self.mode == Mode::Table {
                self.close_find();
                self.goto = None;
                self.lang_menu = None;
                self.anchor = self.caret;
            }
        }
        self.sniff();
        self.poll_packed();

        let is_image = detected.is_some_and(|d| d.image.is_some());
        // The encoding chosen by hand, or (back to) the one detected.
        let shown_encoding = file.as_ref().and_then(|v| match &mut *v.state() {
            FileState::Open { doc, detected, version, change, .. } => {
                let wanted = self.encoding.unwrap_or(detected.encoding);
                if matches!(self.mode, Mode::Text | Mode::Table) && doc.encoding() != wanted {
                    let relines = !(doc.encoding().ascii_newlines() && wanted.ascii_newlines());
                    doc.set_encoding(wanted);
                    if relines {
                        // Lines start elsewhere (UTF-16 has two-byte units).
                        self.jump = Some(self.top.row - self.top.row % wanted.unit() as u64);
                        self.caret -= self.caret % wanted.unit() as u64;
                        self.anchor = self.caret;
                        self.asked.clear();
                    }
                }
                self.detect_format(v, doc, *version, *change);
                Some((doc.encoding(), doc.line_ends()))
            }
            _ => None,
        });
        self.header(ui, header, &look, detected.is_some(), is_image, &mut actions);
        if over && !matches!(self.mode, Mode::Image | Mode::Table) && self.lang_menu.is_none() && self.enc_menu.is_none() && self.csv_menu.is_none() {
            self.wheel_input(ui);
        }

        let (left, right) = match self.target.clone() {
            Target::Nothing => (String::new(), String::new()),
            Target::Note { title, text } => {
                self.body_node = Some(note(ui, &painter, body, theme, &title, &text, self.uid));
                (String::new(), String::new())
            }
            Target::File { .. } | Target::RemoteFile { .. } => match &file {
                Some(view) => self.file_body(ui, body, theme, view),
                None => {
                    if self.next.as_ref().is_some_and(|(_, t)| t.elapsed() >= KEEP_PREVIOUS) {
                        self.body_node = Some(note(ui, &painter, body, theme, "", "Opening…", self.uid));
                    }
                    (String::new(), String::new())
                }
            },
        };
        if let Some(bar) = bar {
            if self.goto.is_some() {
                self.goto_bar(ui, bar, &look);
            } else {
                self.find_bar(ui, bar, &look);
            }
        }
        // The footer, for screen readers: where the view is, on the node
        // of what it shows (read when asked, not at every scroll).
        if let Some(node) = self.body_node {
            let about = [left.as_str(), right.as_str()].iter().filter(|t| !t.is_empty()).copied().collect::<Vec<_>>().join(", ");
            ui.ctx().accesskit_node_builder(node, |b| b.set_description(about));
        }
        self.footer(ui, footer, theme, shown_encoding, detected, left, right);
        self.a11y_focus(ui.ctx());
        // The text of a key comes in the same frame as the key (before or
        // after it): neither of these lasts into the next.
        self.just_typed = None;
        self.after_alt = false;
        actions
    }

    #[allow(clippy::too_many_arguments)]
    fn footer(
        &mut self,
        ui: &mut Ui,
        footer: Rect,
        theme: &Theme,
        shown_encoding: Option<(Encoding, Option<LineEnds>)>,
        detected: Option<Detected>,
        left: String,
        right: String,
    ) {
        let painter = ui.painter().clone();
        let left = match &self.notice {
            Some((text, at)) if at.elapsed() < NOTICE => {
                ui.ctx().request_repaint_after(NOTICE.saturating_sub(at.elapsed()));
                announce(ui.ctx(), egui::Id::unique(("xcmd-viewer-notice", self.uid)), text);
                text.clone()
            }
            _ => left,
        };
        let font = FontId::proportional(12.0);
        let y = footer.center().y;
        let right_w = painter.text(pos2(footer.right() - 12.0, y), Align2::RIGHT_CENTER, right, font.clone(), theme.muted).width();
        let mut x = footer.left() + 12.0;
        // In Text: encoding and language buttons, as in an editor's status bar.
        self.enc_button = Rect::NOTHING;
        self.lang_button = Rect::NOTHING;
        let text_file = matches!(self.mode, Mode::Text | Mode::Table) && matches!(self.target, Target::File { .. } | Target::RemoteFile { .. });
        if let (Some((e, ends)), true) = (shown_encoding, text_file) {
            x += painter.text(pos2(x, y), Align2::LEFT_CENTER, if self.mode == Mode::Table { "Table  ·" } else { "Text  ·" }, font.clone(), theme.muted).width() + 4.0;
            let label = format!("{}{}", e.label(), if self.encoding.is_some() { " •" } else { "" });
            let w = ui.fonts_mut(|f| f.layout_no_wrap(label.clone(), font.clone(), theme.text)).size().x;
            let r = Rect::from_min_size(pos2(x, y - 10.0), vec2(w + 14.0, 20.0));
            let enc_id = egui::Id::unique(("xcmd-viewer-encoding", self.uid));
            let resp = ui.interact(r, enc_id, Sense::click());
            let open = self.enc_menu.is_some();
            let how = if self.encoding.is_some() { "chosen by hand" } else { "detected" };
            ak_button(ui.ctx(), enc_id, r, &format!("Encoding: {}, {how} (E)", e.label()), Ak::Button, true);
            ui.ctx().accesskit_node_builder(enc_id, |b| b.set_expanded(open));
            if open {
                draw_on(&painter, r, theme);
            } else if resp.hovered() {
                painter.rect_filled(r, 5.0, theme.hover);
            }
            painter.text(pos2(r.left() + 7.0, y), Align2::LEFT_CENTER, label, font.clone(), theme.text);
            let tip = if self.encoding.is_some() { "Encoding, chosen by hand (E)" } else { "Encoding, detected (E)" };
            if crate::dialog::on_hover_keys(resp, theme, tip).clicked() {
                if open {
                    self.enc_menu = None;
                } else {
                    self.open_encoding_menu();
                }
            }
            self.enc_button = r;
            x = r.right() + 4.0;
            if self.mode == Mode::Table {
                x = self.csv_separator_button(ui, &painter, x, y, theme, &font);
            } else {
                let language = self.language.as_deref().map_or_else(
                    || {
                        if self.syntax.detecting_language() {
                            "Detecting".to_owned()
                        } else {
                            self.syntax.language().map(language_label).unwrap_or_else(|| "Plain Text".to_owned())
                        }
                    },
                    language_label,
                );
                let label = format!("{}{}", language, if self.language.is_some() { " •" } else { "" });
                let w = ui.fonts_mut(|f| f.layout_no_wrap(label.clone(), font.clone(), theme.text)).size().x;
                let r = Rect::from_min_size(pos2(x, y - 10.0), vec2(w + 14.0, 20.0));
                let lang_id = egui::Id::unique(("xcmd-viewer-language", self.uid));
                let resp = ui.interact(r, lang_id, Sense::click());
                let open = self.lang_menu.is_some();
                ak_button(ui.ctx(), lang_id, r, &format!("Highlighting language: {language} (L)"), Ak::Button, true);
                ui.ctx().accesskit_node_builder(lang_id, |b| b.set_expanded(open));
                if open {
                    draw_on(&painter, r, theme);
                } else if resp.hovered() {
                    painter.rect_filled(r, 5.0, theme.hover);
                }
                painter.text(pos2(r.left() + 7.0, y), Align2::LEFT_CENTER, label, font.clone(), theme.text);
                if crate::dialog::on_hover_keys(resp, theme, &format!("Highlighting language: {language} (L)")).clicked() {
                    if open {
                        self.lang_menu = None;
                    } else {
                        self.open_language_menu();
                    }
                }
                self.lang_button = r;
                x = r.right() + 4.0;
            }
            // How its lines end (in what has been read of it).
            if let Some(ends) = ends {
                x += painter.text(pos2(x, y), Align2::LEFT_CENTER, "·  ", font.clone(), theme.muted).width();
                let r = painter.text(pos2(x, y), Align2::LEFT_CENTER, ends.label(), font.clone(), theme.text);
                ui.ctx().accesskit_node_builder(egui::Id::unique(("xcmd-viewer-line-ends", self.uid)), |b| {
                    b.set_role(egui::accesskit::Role::Label);
                    b.set_label(format!("Line ends: {}", ends.label()));
                    b.set_bounds(ak(r));
                });
                x = r.right() + 4.0 + 7.0;
            }
            if !left.is_empty() {
                x += painter.text(pos2(x, y), Align2::LEFT_CENTER, "·  ", font.clone(), theme.muted).width();
            }
        }
        let left_w = (footer.right() - right_w - 24.0 - x).max(20.0);
        let galley = crate::panel::elide_end(ui, &left, font, theme.muted, left_w);
        painter.galley(pos2(x, y - galley.size().y / 2.0), galley, theme.muted);
        match detected {
            Some(d) if text_file => {
                self.encoding_menu(ui.ctx(), theme, d.encoding);
                if self.mode == Mode::Table { self.csv_separator_menu(ui.ctx(), theme); }
                else { self.language_menu(ui.ctx(), theme); }
            }
            _ => {
                self.enc_menu = None;
                self.lang_menu = None;
                self.csv_menu = None;
            }
        }
    }

    /// The search bar: the field, Match case, ↑ ↓ (the match before /
    /// after), how it went, ✕.
    fn find_bar(&mut self, ui: &mut Ui, bar: Rect, look: &Look<'_>) {
        let theme = look.theme;
        let id = egui::Id::unique(("xcmd-viewer-find", self.uid));
        let hex = self.mode == Mode::Hex;
        let Some(f) = self.find.as_mut() else { return };
        let painter = ui.painter().clone();
        let y = bar.center().y;
        // The field takes the whole bar but for ↑ ↓, the status and ✕ after
        // it, with Aa, ab and .* at its right end, as Find files' Containing.
        let close_r = Rect::from_min_size(pos2(bar.right() - 30.0, y - 10.0), vec2(24.0, 20.0));
        let right = (close_r.left() - 6.0 - FIND_STATUS_W - 2.0 * 24.0 - 2.0 - 6.0).max(bar.left() + 6.0 + 160.0);
        let field = Rect::from_min_max(pos2(bar.left() + 6.0, bar.top() + 3.0), pos2(right, bar.bottom() - 3.0));
        let typing = f.typing && look.focused;
        let border = if typing { Stroke::new(1.5_f32, theme.accent) } else { Stroke::new(1.0_f32, theme.border) };
        painter.rect(field, 6.0, theme.raised, border, egui::StrokeKind::Inside);
        let toggles_w = 3.0 * 26.0 + 2.0 * 2.0 + 4.0;
        let text_x = field.left() + 8.0;
        let max_w = field.width() - 16.0 - toggles_w;
        let resp = ui.interact(field, id.with("field"), Sense::click_and_drag());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::Text);
        }
        if resp.is_pointer_button_down_on() {
            f.typing = true;
        }
        crate::panel::field_mouse(ui, &resp, &mut f.edit, text_x, max_w);
        let bad = f.status.as_ref().is_some_and(|(_, bad)| *bad);
        if f.edit.is_empty() {
            let hint = match (f.regex, hex) {
                (true, false) => "Find: a regular expression",
                (true, true) => "Find bytes: a regular expression (\\xDE.\\xBE)",
                (false, true) => "Find text, or bytes: 41 42 FF",
                (false, false) => "Find",
            };
            painter.text(pos2(text_x, y), Align2::LEFT_CENTER, hint, FontId::proportional(13.5), theme.faint);
        }
        let color = if bad && !f.edit.is_empty() { theme.error } else { theme.text };
        crate::panel::draw_line_edit(ui, &painter, &f.edit, text_x, max_w, field, color, typing, theme);

        // The toggles, right to left (on top of the field, so theirs are the clicks).
        let mut tx = field.right() - 4.0;
        let mut toggled = None;
        for (key, label, tip, on) in [
            ("regex", ".*", "Regular expression (Alt+R)", f.regex),
            ("words", "ab", "Whole words (Alt+W)", f.whole_words),
            ("case", "Aa", "Match case (Alt+C)", f.match_case),
        ] {
            let r = Rect::from_center_size(pos2(tx - 13.0, field.center().y), vec2(26.0, (field.height() - 8.0).max(12.0)));
            tx -= 26.0 + 2.0;
            let toggle = ui.interact(r, id.with(key), Sense::click());
            ak_button(ui.ctx(), id.with(key), r, tip, Ak::Toggle(on), true);
            crate::find_dlg::paint_toggle(ui, theme, r, on, toggle.hovered(), false, true, label);
            if crate::dialog::on_hover_keys(toggle, theme, tip).clicked() {
                toggled = Some(key);
            }
        }
        let mut x = field.right() + 6.0;
        {
            let hint = match (f.regex, hex) {
                (true, false) => "a regular expression",
                (true, true) => "bytes: a regular expression",
                (false, true) => "text, or bytes in hex",
                (false, false) => "text",
            };
            let value = f.edit.text().to_owned();
            ui.ctx().accesskit_node_builder(id.with("field"), |b| {
                b.set_role(egui::accesskit::Role::SearchInput);
                b.set_label("Find");
                b.set_placeholder(hint);
                b.set_value(value);
                b.set_bounds(ak(field));
            });
        }
        let mut button = |ui: &mut Ui, key: &str, w: f32, on: bool, tip: &str, kind: Ak| {
            let r = Rect::from_min_size(pos2(x, y - 10.0), vec2(w, 20.0));
            x += w + 2.0;
            let resp = ui.interact(r, id.with(key), Sense::click());
            ak_button(ui.ctx(), id.with(key), r, tip, kind, true);
            if on {
                draw_on(ui.painter(), r, theme);
            } else if resp.hovered() {
                ui.painter().rect_filled(r, 5.0, theme.hover);
            }
            let clicked = resp.clicked();
            crate::dialog::on_hover_keys(resp, theme, tip);
            (r, clicked)
        };
        let (r, up) = button(ui, "prev", 24.0, false, "The match before (Shift+Enter, Shift+F3)", Ak::Button);
        chevron(&painter, r.center(), true, theme.text);
        let (r, down) = button(ui, "next", 24.0, false, "The next match (Enter, F3)", Ak::Button);
        chevron(&painter, r.center(), false, theme.text);
        let close = ui.interact(close_r, id.with("close"), Sense::click());
        ak_button(ui.ctx(), id.with("close"), close_r, "Close the search (Esc)", Ak::Button, true);
        if close.hovered() {
            painter.rect_filled(close_r, 5.0, theme.hover);
        }
        cross(&painter, close_r.center(), theme.muted);
        if let Some((text, bad)) = &f.status {
            let w = (close_r.left() - x - 16.0).max(10.0);
            let galley = crate::panel::elide_end(ui, text, FontId::proportional(12.5), if *bad { theme.error } else { theme.muted }, w);
            painter.galley(pos2(x + 8.0, y - galley.size().y / 2.0), galley, theme.muted);
            // Read out as it changes ("3 of 17", "No matches").
            announce(ui.ctx(), id.with("status"), text);
        }
        if let Some(key) = toggled {
            if let Some(f) = &mut self.find {
                match key {
                    "case" => f.match_case = !f.match_case,
                    "words" => f.whole_words = !f.whole_words,
                    _ => f.regex = !f.regex,
                }
            }
            self.restart_find();
        } else if up || down {
            if let Some(f) = &mut self.find {
                f.typing = true;
            }
            self.ops.push(Op::Find(if up { Direction::Backward } else { Direction::Forward }, false));
        }
        if crate::dialog::on_hover_keys(close, theme, "Close the search (Esc)").clicked() {
            self.close_find();
        }
    }

    /// The file's name, and the buttons: Text / Hex, Format, Wrap, ⧉ (pane), ✕.
    #[allow(clippy::too_many_arguments)]
    fn header(
        &mut self,
        ui: &mut Ui,
        header: Rect,
        look: &Look<'_>,
        has_file: bool,
        is_image: bool,
        actions: &mut Vec<Action>,
    ) {
        let x = self.header_controls(ui, header, look, has_file, is_image, self.format_kind.is_some(), self.is_csv(), actions);
        self.header_name(ui, header, look, x);
    }

    #[allow(clippy::too_many_arguments)]
    fn header_controls(
        &mut self,
        ui: &mut Ui,
        header: Rect,
        look: &Look<'_>,
        has_file: bool,
        is_image: bool,
        format_supported: bool,
        table_supported: bool,
        actions: &mut Vec<Action>,
    ) -> f32 {
        let theme = look.theme;
        let painter = ui.painter().clone();
        let mut x = header.right() - 8.0;
        let y = header.center().y;
        let id = egui::Id::unique(("xcmd-viewer-header", self.uid));
        // A window has its own close button.
        if !look.in_window {
            let (r, close) = header_button(ui, theme, id.with("close"), &mut x, y, 26.0, false, true, "Close (Esc, Shift+F3)", Ak::Button);
            cross(&painter, r.center(), theme.muted);
            if close {
                actions.push(Action::Close);
            }
            let (r, pop) = header_button(ui, theme, id.with("pop"), &mut x, y, 26.0, false, has_file, "Open in a window (F3)", Ak::Button);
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
        let (r, wrap) = header_button(ui, theme, id.with("wrap"), &mut x, y, 48.0, self.wrap && can_wrap, can_wrap, "Wrap long lines (W)", Ak::Toggle(self.wrap && can_wrap));
        label(r, "Wrap", can_wrap);
        if wrap {
            self.toggle_wrap();
        }
        let can_format = can_wrap && format_supported;
        let (r, format) = header_button(ui, theme, id.with("format"), &mut x, y, 58.0,
            self.format && can_format, can_format, "Format JSON, XML, HTML, CSS, JS/JSX or TS/TSX (display only) (F)",
            Ak::Toggle(self.format && can_format));
        label(r, "Format", can_format);
        if format { self.toggle_format(format_supported); }
        x -= 6.0;
        let kind = self.shown_kind();
        let image_mode = self.mode == Mode::Image;
        let mut image = false;
        if is_image {
            let (r, clicked) = header_button(ui, theme, id.with("image"), &mut x, y, 52.0, image_mode && has_file, has_file, "Image (3)", Ak::Radio(image_mode && has_file));
            label(r, "Image", has_file);
            image = clicked;
        }
        if table_supported {
            let (r, table) = header_button(ui, theme, id.with("table"), &mut x, y, 48.0, self.mode == Mode::Table && has_file, has_file, "CSV table", Ak::Radio(self.mode == Mode::Table && has_file));
            label(r, "Table", has_file);
            if table { self.set_mode(Mode::Table, kind); }
        }
        let (r, hex) = header_button(ui, theme, id.with("hex"), &mut x, y, 40.0, self.mode == Mode::Hex && has_file, has_file, "Hex (2)", Ak::Radio(self.mode == Mode::Hex && has_file));
        label(r, "Hex", has_file);
        let (r, txt) = header_button(ui, theme, id.with("text"), &mut x, y, 44.0, text_mode && has_file, has_file, "Text (1)", Ak::Radio(text_mode && has_file));
        label(r, "Text", has_file);
        if hex {
            self.set_mode(Mode::Hex, kind);
        }
        if txt {
            self.set_mode(Mode::Text, kind);
        }
        if image {
            self.set_mode(Mode::Image, kind);
        }
        x
    }

    fn header_name(&self, ui: &mut Ui, header: Rect, look: &Look<'_>, right: f32) {
        let theme = look.theme;
        let painter = ui.painter().clone();
        let y = header.center().y;
        let id = egui::Id::unique(("xcmd-viewer-header", self.uid)).with("path");
        let name = match &self.target {
            Target::File { name, .. } | Target::RemoteFile { name, .. } => name.as_str(),
            Target::Note { title, .. } => title.as_str(),
            Target::Nothing => "",
        };
        let color = if look.focused || look.in_window { theme.text } else { theme.muted };
        let max_w = (right - header.left() - 20.0).max(30.0);
        // (A name from search results has a path in it: shortened from the
        // start, as paths are.)
        let sep = match &self.target {
            Target::RemoteFile { .. } => "/",
            Target::Note { title, .. } => name_sep(title),
            _ => std::path::MAIN_SEPARATOR_STR,
        };
        let (galley, cut) = crate::panel::elide_name(ui, name, FontId::proportional(15.0), color, false, max_w, sep);
        let name_rect = Rect::from_min_size(pos2(header.left() + 12.0, y - galley.size().y / 2.0), galley.size());
        painter.galley(name_rect.min, galley, color);
        // The folder it is in: in a window nothing else says (the quick
        // view has its list beside it). Shortened from the left if need be;
        // the whole path shows when hovered, in both.
        // A value viewed from a file made for it: where it is from instead.
        // In a window, the table and the row; below the rows, the row only,
        // the table being over them (and nothing more when hovered).
        let place = match &self.target {
            Target::File { place: Some(place), .. } => Some(if look.in_window { place.whole() } else { place.item.clone() }),
            _ => None,
        };
        let path = match &self.target {
            _ if place.is_some() => place.as_deref().unwrap_or_default(),
            Target::File { path, .. } | Target::RemoteFile { path, .. } => path.as_str(),
            _ => {
                if cut {
                    ui.interact(name_rect, id, Sense::hover()).on_hover_text(name);
                }
                return;
            }
        };
        let mut hover = name_rect;
        if look.in_window || place.is_some() {
            let folder = if place.is_some() { path } else { parent_of(path) };
            let room = max_w - name_rect.width() - 14.0;
            if !folder.is_empty() && room > 40.0 {
                let galley = crate::panel::elide_start(ui, folder, FontId::proportional(12.5), theme.muted, room);
                let at = pos2(name_rect.right() + 14.0, y - galley.size().y / 2.0);
                hover = hover.union(Rect::from_min_size(at, galley.size()));
                painter.galley(at, galley, theme.muted);
            }
        }
        ui.interact(hover, id, Sense::hover()).on_hover_text(path);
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
            self.body_node = Some(note(ui, &painter, body, theme, "Can't show this file", &message, self.uid));
            return (String::new(), String::new());
        }
        let FileState::Open { doc, detected, error, modified, version, change } = &mut *state else { return (String::new(), String::new()) };
        let (detected, error) = (*detected, error.clone());

        // The file changed on disk: it grew (follow it, if its end was on
        // screen), or it is new (keep the place, as far as it goes).
        if *version != self.seen_version {
            self.seen_version = *version;
            self.asked.clear();
            match *change {
                Change::Grew => {}
                Change::Replaced => {
                    if self.mode == Mode::Text {
                        self.jump = Some(self.top.row);
                    }
                    self.pending = 0;
                    self.say("The file changed");
                }
                Change::None => {}
            }
            if self.at_end && *change != Change::None {
                self.to_end = true;
            }
            if self.mode == Mode::Image {
                self.picture = None;
            }
        }
        let source = (self.mode == Mode::Text).then(|| highlight::Source {
            file: Arc::as_ptr(view) as usize,
            version: *version,
            encoding: doc.encoding(),
            name: self.shown_name(),
            language: self.language.clone(),
            dark: theme.dark,
            bg: theme.panel,
            more_contrast: theme.more_contrast,
        });
        self.syntax.set_source(source);
        self.format_waiting = false;
        doc.begin_format_frame((self.mode == Mode::Text && self.format).then_some(self.format_kind).flatten());
        if self.mode == Mode::Image {
            let (len, modified) = (doc.len(), *modified);
            drop(state);
            return self.image_body(ui, body, theme, view, &detected, len, modified);
        }
        if self.mode == Mode::Table {
            let (encoding, len, version) = (doc.encoding(), doc.len(), *version);
            drop(state);
            return self.csv_body(ui, body, theme, view, encoding, detected.bom, version, len);
        }
        let font = FontId::monospace(FONT_SIZE);
        let char_w = ui.fonts_mut(|f| f.layout_no_wrap("0123456789".to_owned(), font.clone(), Color32::WHITE)).size().x / 10.0;
        // A scrollbar along the bottom (Text, not wrapped, a line wider than the view).
        let across = self.mode == Mode::Text && !self.wrap && self.hbar;
        let bottom = if across { body.bottom() - BAR_W - 1.0 } else { body.bottom() };
        let content = Rect::from_min_max(pos2(body.left() + PAD, body.top() + 4.0), pos2(body.right() - BAR_W - 4.0, bottom));
        let track = Rect::from_min_max(pos2(body.right() - BAR_W - 1.0, body.top() + 2.0), pos2(body.right() - 2.0, bottom - 2.0));
        let htrack = across.then(|| Rect::from_min_max(pos2(body.left() + 2.0, bottom), pos2(track.left() - 2.0, body.bottom() - 1.0)));
        let visible = ((content.height() / LINE_H).floor() as usize).max(1);
        self.visible = visible;
        let p = painter.with_clip_rect(body.intersect(painter.clip_rect()));
        let mut want = if self.format_source.is_none() && !doc.is_empty() { vec![0] } else { Vec::new() };
        let len = doc.len();
        self.caret = self.caret.min(len);
        self.anchor = self.anchor.min(len);
        self.file_ops(ui.ctx(), view, doc, &detected);
        let position = match self.mode {
            Mode::Text => self.text_body(ui, &p, doc, content, track, htrack, char_w, &font, theme, &mut want),
            Mode::Hex => self.hex_body(ui, &p, doc, content, track, char_w, &font, theme, &mut want),
            Mode::Image => String::new(), // see `image_body`
            Mode::Table => String::new(), // see `csv_body`
        };
        let mut left = match self.mode {
            // "Text · <encoding button>" come first (see `show`).
            Mode::Text => {
                let mut l = self.size_label(doc.len());
                if let Some(e) = error.as_deref() {
                    l.push_str(&format!("  ·  {e}"));
                }
                l
            }
            _ => describe(&detected, doc.encoding(), self.mode, &self.size_label(doc.len()), error.as_deref()),
        };
        let (s, e) = self.selection();
        if s < e {
            left.push_str(&format!("  ·  {} selected", fmt::size(e - s)));
        }
        drop(state);
        // Repeated requests only when something new is wanted.
        if self.format_waiting { ui.ctx().request_repaint(); }
        if want != self.asked {
            self.loader.want(view, want.clone());
            self.asked = want;
        }
        (left, position)
    }

    fn file_ops(&mut self, ctx: &egui::Context, view: &Arc<FileView>, doc: &mut Doc, detected: &Detected) {
        if self.ops.contains(&Op::Copy) {
            self.ops.retain(|o| *o != Op::Copy);
            self.start_copy(view, doc, detected);
        }
        // Search: the selection into the field when it opens; searches
        // asked for; one that ended.
        let (s, e) = self.selection();
        let hex = self.mode == Mode::Hex;
        if let Some(f) = self.find.as_mut().filter(|f| f.prefill) {
            f.prefill = false;
            if s < e && e - s <= 256 {
                if let Ok(b) = doc.bytes(s, e) {
                    let text = match (hex, f.regex) {
                        (true, false) => b.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" "),
                        (true, true) => b.iter().map(|b| format!("\\x{b:02X}")).collect(),
                        (false, false) => doc.encoding().decode(&b),
                        (false, true) => find::escape(&doc.encoding().decode(&b)),
                    };
                    if !text.contains(['\n', '\r']) && text != f.edit.text() {
                        f.edit = LineEdit::new(&text);
                        f.needle = None;
                    }
                }
            }
            f.edit.select_all();
        }
        let finds: Vec<Op> = self.ops.iter().copied().filter(|o| matches!(o, Op::Find(..))).collect();
        self.ops.retain(|o| !matches!(o, Op::Find(..)));
        for op in finds {
            if let Op::Find(dir, from_origin) = op {
                self.start_find(view, doc, dir, from_origin);
            }
        }
        self.poll_find(ctx);
        if self.ops.contains(&Op::Go) {
            self.ops.retain(|o| *o != Op::Go);
            self.start_goto(view, doc);
        }
        self.poll_goto(ctx);
    }

    /// Image mode: the image, fitted to the view or zoomed; the wheel zooms
    /// (where the mouse is), dragging moves it, a double-click switches
    /// between fitting and 100 %.
    #[allow(clippy::too_many_arguments)]
    fn image_body(
        &mut self,
        ui: &mut Ui,
        body: Rect,
        theme: &Theme,
        view: &Arc<FileView>,
        detected: &Detected,
        len: u64,
        modified: Option<SystemTime>,
    ) -> (String, String) {
        let ctx = ui.ctx().clone();
        let painter = ui.painter().with_clip_rect(body.intersect(ui.clip_rect()));
        let mut left = format!("Image  ·  {}  ·  {}", detected.image.unwrap_or("Unknown format"), self.size_label(len));
        let key = (view.path.clone(), modified);
        if self.picture.is_none() {
            if let Some(i) = (!view.is_remote()).then(|| self.pictures.iter().position(|(k, _)| *k == key)).flatten() {
                let entry = self.pictures.remove(i);
                self.picture = Some(Picture::Ready(entry.1.clone()));
                self.pictures.push(entry);
            } else {
                if view.is_remote() {
                    self.picture = if len > picture::MAX_FILE {
                        Some(Picture::Failed(format!("It is larger than {} MB", picture::MAX_FILE / 1024 / 1024)))
                    } else {
                        Some(Picture::Reading(self.loader.read_bounded(view, 0, len, picture::MAX_FILE), Instant::now()))
                    };
                } else {
                    let max_side = ctx.input(|i| i.max_texture_side).min(16 * 1024) as u32;
                    let own = self.ctx.clone();
                    let decoder = self.decoder.get_or_insert_with(|| Decoder::new(Arc::new(move || own.request_repaint_of(egui::ViewportId::ROOT))));
                    self.picture = Some(Picture::Decoding(decoder.decode(view.path.clone(), max_side), Instant::now()));
                }
            }
        }
        if let Some(Picture::Reading(rx, since)) = &self.picture {
            match rx.try_recv() {
                Ok(Ok(bytes)) => {
                    let max_side = ctx.input(|i| i.max_texture_side).min(16 * 1024) as u32;
                    let own = self.ctx.clone();
                    let decoder = self.decoder.get_or_insert_with(|| Decoder::new(Arc::new(move || own.request_repaint_of(egui::ViewportId::ROOT))));
                    self.picture = Some(Picture::Decoding(decoder.decode_data(bytes, max_side), *since));
                }
                Ok(Err(e)) => self.picture = Some(Picture::Failed(e.to_string())),
                Err(TryRecvError::Disconnected) => self.picture = Some(Picture::Failed("The image could not be read".into())),
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(Picture::Decoding(rx, _)) = &self.picture {
            match rx.try_recv() {
                Ok(Ok(p)) => {
                    let shown = upload_picture(&ctx, self.uid, p);
                    if !view.is_remote() {
                        self.pictures.push((key.clone(), shown.clone()));
                        if self.pictures.len() > PICTURES {
                            self.pictures.remove(0);
                        }
                    }
                    self.picture = Some(Picture::Ready(shown));
                }
                Ok(Err(e)) => self.picture = Some(Picture::Failed(e)),
                Err(TryRecvError::Disconnected) => self.picture = Some(Picture::Failed("The image could not be read".into())),
                Err(TryRecvError::Empty) => {}
            }
        }
        // The view less the room of the scrollbars shown; Fit is measured on
        // all of it, so a fitted image never has them.
        let full = body;
        let room = |(down, across): (bool, bool)| {
            Rect::from_min_max(
                full.min,
                full.max - vec2(if down { BAR_W + 1.0 } else { 0.0 }, if across { BAR_W + 1.0 } else { 0.0 }),
            )
        };
        let mut area = room(self.img_bars);
        let ppp = ctx.pixels_per_point();
        let natural = |p: &ShownPicture| vec2(p.width as f32, p.height as f32) / ppp;
        let fit_of = |n: Vec2| (full.width() / n.x).min(full.height() / n.y).min(1.0);
        let mut shown = match &self.picture {
            Some(Picture::Ready(p)) => p.clone(),
            Some(Picture::Failed(e)) => {
                let e = e.clone();
                self.body_node = Some(note(ui, &painter, body, theme, "Can't show this image", &e, self.uid));
                return (left, "Hex: 2".to_owned());
            }
            Some(Picture::Reading(_, since) | Picture::Decoding(_, since)) => {
                // The image before stays a moment, so moving through images
                // doesn't flash an empty view.
                match &self.previous {
                    Some(prev) if since.elapsed() < KEEP_PREVIOUS * 2 => {
                        let n = natural(prev);
                        let rect = Rect::from_center_size(full.center(), n * fit_of(n));
                        painter.image(prev.texture.id(), rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                        ctx.request_repaint_after(KEEP_PREVIOUS * 2 - since.elapsed());
                    }
                    _ => self.body_node = Some(note(ui, &painter, body, theme, "", "Decoding…", self.uid)),
                }
                return (left, String::new());
            }
            None => return (left, String::new()),
        };
        self.previous = Some(shown.clone());
        let size = natural(&shown);
        let fit = fit_of(size);
        let mut zoom = self.zoom.unwrap_or(fit);
        // Zooms to `new`, keeping the point `at` of the image where it is.
        let zoom_at = |zoom: &mut f32, pan: &mut Vec2, new: f32, at: Pos2| {
            let new = new.clamp(MIN_ZOOM.min(fit), MAX_ZOOM);
            let center = area.center() + *pan;
            let moved = at - (at - center) * (new / *zoom);
            *pan = moved - area.center();
            *zoom = new;
        };
        let mut pan = self.pan;
        let mut fitting = self.zoom.is_none();
        for op in std::mem::take(&mut self.ops) {
            match op {
                Op::Zoom(Zoom::In) => {
                    let new = zoom * ZOOM_STEP;
                    zoom_at(&mut zoom, &mut pan, new, area.center());
                }
                Op::Zoom(Zoom::Out) => {
                    let new = zoom / ZOOM_STEP;
                    zoom_at(&mut zoom, &mut pan, new, area.center());
                }
                Op::Zoom(Zoom::Actual) => zoom_at(&mut zoom, &mut pan, 1.0, area.center()),
                Op::Zoom(Zoom::Fit) => {
                    fitting = true;
                    continue;
                }
                Op::Move(m, _) => {
                    let page = area.height() * 0.9;
                    pan += match m {
                        Motion::WordLeft => vec2(area.width() * 0.9, 0.0),
                        Motion::WordRight => vec2(-area.width() * 0.9, 0.0),
                        Motion::Left => vec2(PAN_STEP, 0.0),
                        Motion::Right => vec2(-PAN_STEP, 0.0),
                        Motion::Up => vec2(0.0, PAN_STEP),
                        Motion::Down => vec2(0.0, -PAN_STEP),
                        Motion::PageUp => vec2(0.0, page),
                        Motion::PageDown => vec2(0.0, -page),
                        Motion::LineStart | Motion::Start => vec2(f32::INFINITY, f32::INFINITY),
                        Motion::LineEnd | Motion::End => vec2(-f32::INFINITY, -f32::INFINITY),
                    };
                    continue;
                }
                Op::Lines(n) => {
                    pan.y -= n as f32 * LINE_H * 3.0;
                    continue;
                }
                Op::Copy => {
                    self.say("Copying images isn't possible yet");
                    continue;
                }
                Op::SelectAll | Op::Find(..) | Op::Go | Op::GoTo(..) => continue,
            }
            fitting = false;
        }

        // The mouse, on the image only: not in the scrollbars' room.
        let resp = ui.interact(area, egui::Id::unique(("xcmd-viewer-image", self.uid)), Sense::click_and_drag());
        self.body_node = Some(resp.id);
        let name = format!("{}, Image, {} × {}", self.shown_name(), grouped(u64::from(shown.width)), grouped(u64::from(shown.height)));
        ui.ctx().accesskit_node_builder(resp.id, |b| {
            b.set_role(egui::accesskit::Role::Image);
            b.set_label(name);
            b.set_bounds(ak(area));
        });
        let hover = resp.hover_pos();
        if let Some(at) = hover {
            let notches = ui.input(|i| {
                let mut n = 0.0;
                for e in &i.events {
                    if let egui::Event::MouseWheel { unit, delta, modifiers, .. } = e {
                        if modifiers.command || modifiers.ctrl {
                            continue; // the app's zoom
                        }
                        n += match unit {
                            egui::MouseWheelUnit::Line => delta.y,
                            egui::MouseWheelUnit::Point => delta.y / 50.0,
                            egui::MouseWheelUnit::Page => delta.y * 3.0,
                        };
                    }
                }
                n
            });
            if notches != 0.0 {
                let new = zoom * ZOOM_STEP.powf(notches);
                zoom_at(&mut zoom, &mut pan, new, at);
                fitting = false;
            }
            if resp.double_clicked() {
                if fitting || (zoom - fit).abs() < 1e-4 {
                    zoom_at(&mut zoom, &mut pan, 1.0, at);
                    fitting = false;
                } else {
                    fitting = true;
                }
            }
        }
        // Middle-button autoscroll moves a zoomed-in image the other way.
        let larger = egui::Vec2b::new(size.x * zoom > area.width() + 0.5, size.y * zoom > area.height() + 0.5);
        let auto = crate::autoscroll::delta(ui, resp.id, area, if fitting { egui::Vec2b::FALSE } else { larger });
        if resp.dragged() {
            pan += resp.drag_delta();
            ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        } else if auto != Vec2::ZERO {
            pan -= auto;
        } else if resp.hovered() && larger.any() {
            ui.ctx().set_cursor_icon(CursorIcon::Grab);
        }
        if fitting {
            zoom = fit;
            pan = Vec2::ZERO;
        }
        // The bars this size needs; one can make room short for the other.
        let shown_size = size * zoom;
        let mut bars = (false, false);
        for _ in 0..2 {
            let r = room(bars);
            bars = (shown_size.y > r.height() + 0.25, shown_size.x > r.width() + 0.25);
        }
        if bars != self.img_bars {
            // Keeps the image's center where it was on the screen.
            let before = area.center();
            self.img_bars = bars;
            area = room(bars);
            pan += before - area.center();
            ctx.request_repaint();
        }
        // No empty space beside an image larger than the view.
        let excess = ((shown_size - area.size()) / 2.0).max(Vec2::ZERO);
        pan = pan.clamp(-excess, excess);
        self.zoom = (!fitting).then_some(zoom);
        self.pan = pan;

        if let Some(tree) = shown.svg.clone() {
            let desired = svg_raster_side(shown.width, shown.height, zoom, ctx.input(|i| i.max_texture_side));
            if self.svg_failed.is_some_and(|side| side != desired) {
                self.svg_failed = None;
            }
            if self.svg_pending.as_ref().is_some_and(|(side, _)| *side != desired) {
                self.svg_pending = None;
            }
            if let Some((side, rx)) = &self.svg_pending {
                let result = match rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(TryRecvError::Disconnected) => Some(Err("The image could not be rasterized".into())),
                    Err(TryRecvError::Empty) => None,
                };
                if let Some(result) = result {
                    let side = *side;
                    self.svg_pending = None;
                    match result {
                        Ok(p) => {
                            shown = upload_picture(&ctx, self.uid, p);
                            self.picture = Some(Picture::Ready(shown.clone()));
                            self.previous = Some(shown.clone());
                            if let Some((_, cached)) = self.pictures.iter_mut().find(|(k, _)| *k == key) {
                                *cached = shown.clone();
                            }
                            self.svg_failed = None;
                        }
                        Err(error) => {
                            self.svg_failed = Some(side);
                            self.say(format!("Couldn't rasterize SVG: {error}"));
                        }
                    }
                }
            }
            if self.svg_pending.is_none() && self.svg_failed != Some(desired) && shown.raster_side != desired {
                let own = self.ctx.clone();
                let decoder = self.decoder.get_or_insert_with(|| Decoder::new(Arc::new(move || own.request_repaint_of(egui::ViewportId::ROOT))));
                self.svg_pending = Some((desired, decoder.rasterize_svg(tree, desired)));
            }
        }

        let rect = Rect::from_center_size(area.center() + pan, shown_size);
        painter.with_clip_rect(area.intersect(painter.clip_rect())).image(shown.texture.id(), rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        self.image_scrollbars(ui, body, area, shown_size, theme);
        left.push_str(&format!("  ·  {} × {}", grouped(u64::from(shown.width)), grouped(u64::from(shown.height))));
        let percent = (zoom * 100.0).round();
        let right = if fitting { format!("Fit  ·  {percent}%") } else { format!("{percent}%") };
        (left, right)
    }

    /// Scrollbars along the sides where a zoomed image is larger than the
    /// view: where it is, and to move it (as dragging the image does).
    fn image_scrollbars(&mut self, ui: &mut Ui, body: Rect, area: Rect, size: Vec2, theme: &Theme) {
        let excess = ((size - area.size()) / 2.0).max(Vec2::ZERO);
        let (down, across) = (excess.y > 0.25, excess.x > 0.25);
        let before = self.pan;
        if down {
            let track = Rect::from_min_max(
                pos2(area.right(), body.top() + 2.0),
                pos2(body.right() - 2.0, area.bottom() - 2.0),
            );
            // The pan is `excess` with the image's top at the view's top.
            let fraction = ((excess.y - self.pan.y) / (2.0 * excess.y)) as f64;
            match self.bar(ui, track, fraction, f64::from(area.height() / size.y), theme, false) {
                Some(ScrollTo::Fraction(f)) => self.pan.y = excess.y - f as f32 * 2.0 * excess.y,
                Some(ScrollTo::Page(n)) => self.pan.y -= n as f32 * area.height() * 0.9,
                None => {}
            }
        }
        if across {
            let track = Rect::from_min_max(
                pos2(body.left() + 2.0, area.bottom()),
                pos2(area.right() - 2.0, body.bottom() - 2.0),
            );
            let fraction = ((excess.x - self.pan.x) / (2.0 * excess.x)) as f64;
            match self.bar(ui, track, fraction, f64::from(area.width() / size.x), theme, true) {
                Some(ScrollTo::Fraction(f)) => self.pan.x = excess.x - f as f32 * 2.0 * excess.x,
                Some(ScrollTo::Page(n)) => self.pan.x -= n as f32 * area.width() * 0.9,
                None => {}
            }
        }
        self.pan = self.pan.clamp(-excess, excess);
        if self.pan != before {
            ui.ctx().request_repaint();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn text_body(
        &mut self,
        ui: &mut Ui,
        p: &egui::Painter,
        doc: &mut Doc,
        content: Rect,
        track: Rect,
        htrack: Option<Rect>,
        char_w: f32,
        font: &FontId,
        theme: &Theme,
        want: &mut Vec<u64>,
    ) -> String {
        let visible = self.visible;
        let view_cols = ((content.width() / char_w).floor() as usize).max(1);
        let cols = self.wrap.then_some(view_cols);
        if cols != self.cols {
            self.top.sub = 0;
            self.cols = cols;
        }
        self.text_ops(doc, cols, visible, want);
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
                Err(m) => self.wait_for_text(m, want),
            }
        }
        if self.pending != 0 && self.jump.is_none() && !self.to_end {
            let down = self.pending > 0;
            let s = text::scroll(doc, self.top, self.pending, cols);
            self.top = s.pos;
            self.pending = s.left;
            if let Some(m) = s.missing {
                self.wait_for_text(m, want);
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
        if self.reveal {
            self.reveal_text(doc, cols, visible, view_cols, want);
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

        // The lines on screen, with the selection and the cursor.
        let (sel_from, sel_to) = self.selection();
        let sel_color = if self.focused { theme.selection } else { inactive_selection(theme) };
        let mark_color = mark_color(theme);
        let marks = self.marks(doc, self.top.row, 4 * BLOCK as u64);
        let is_match = self.current_match().is_some();
        // Drawn this frame, blinking (see `caret`).
        let blink_on = self.shows_caret() && crate::caret::visible(ui.ctx(), (self.uid, self.caret, self.anchor, self.mode));
        let max_chars = view_cols + 1;
        let mut lays: Vec<Arc<RowLayout>> = Vec::new();
        let mut lines: Vec<TextLine> = Vec::new();
        let mut pos = self.top;
        let mut y = content.top();
        let mut end = self.top.row;
        self.at_end = false;
        'rows: while lines.len() <= visible {
            let lay = match text::row_layout(doc, pos.row) {
                Ok(l) => l,
                Err(m) => {
                    self.wait_for_text(m, want);
                    if lines.is_empty() {
                        let message = if doc.is_formatted() { "Formatting…" } else { "Reading…" };
                        p.text(pos2(content.left(), content.top() + TEXT_MID), Align2::LEFT_CENTER, message, font.clone(), theme.faint);
                    }
                    break;
                }
            };
            let row = pos.row;
            let n = lay.cells.len();
            let count = lay.lines(cols);
            // Where the selection and the cursor are in this row, in cells.
            let index = |x: u64| if x <= row { 0 } else { lay.index_of((x - row).min(u64::from(lay.content)) as u32) };
            let (sa, sb) = (index(sel_from), index(sel_to));
            let line_end = row + u64::from(lay.content);
            let end_selected = sel_from <= line_end && sel_to > line_end && lay.len > lay.content;
            let last_row = row + u64::from(lay.len) >= doc.len();
            let caret = (blink_on && self.caret >= row && (self.caret < row + u64::from(lay.len) || last_row)).then(|| index(self.caret));
            let spans = self.syntax.row(row);
            for k in pos.sub..count {
                let range = lay.line_range(k, cols);
                let (start, stop, left) = match cols {
                    Some(_) => (range.start, range.end, range.start),
                    None => ((range.start + self.hscroll).min(range.end),
                        (range.start + self.hscroll + max_chars).min(range.end), range.start + self.hscroll),
                };
                let x_of = |idx: usize| content.left() + (idx as f32 - left as f32) * char_w;
                for &(ma, mb) in &marks {
                    // The current match is drawn as the selection.
                    if is_match && (ma, mb) == (sel_from, sel_to) {
                        continue;
                    }
                    if mb > row && ma < row + u64::from(lay.len) {
                        let (a, b) = (index(ma).max(start), index(mb).min(stop));
                        if a < b {
                            theme.text_band(p, Rect::from_min_max(pos2(x_of(a), y), pos2(x_of(b), y + LINE_H)), 2.0, mark_color);
                        }
                    }
                }
                let (a, b) = (sa.max(start), sb.min(stop));
                if a < b {
                    let r = Rect::from_min_max(pos2(x_of(a), y), pos2(x_of(b), y + LINE_H));
                    theme.text_band(p, r, if is_match { 2.0 } else { 0.0 }, sel_color);
                    if is_match {
                        p.rect_stroke(r, 2.0, match_stroke(theme), egui::StrokeKind::Inside);
                    }
                }
                if end_selected && k + 1 == count {
                    let x = x_of(n);
                    theme.text_band(p, Rect::from_min_max(pos2(x, y), pos2(x + char_w * 0.6, y + LINE_H)), 0.0, sel_color);
                }
                let cells = &lay.cells[start..stop];
                match &spans {
                    Some(spans) => {
                        // Under High Contrast, no syntax colors: all in the text color.
                        let spans: &[highlight::Span] = if theme.high_contrast.is_some() { &[] } else { &spans[..] };
                        let galley = p.layout_job(highlight::layout(cells, spans, font, theme.text));
                        p.galley(pos2(content.left(), y + (LINE_H - galley.size().y) / 2.0), galley, theme.text);
                    }
                    None => {
                        let piece: String = cells.iter().map(|c| c.ch).collect();
                        p.text(pos2(content.left(), y + TEXT_MID), Align2::LEFT_CENTER, piece, font.clone(), theme.text);
                    }
                }
                if let Some(c) = caret {
                    if lay.line_of(c, cols) == k {
                        let x = x_of(c).max(content.left());
                        p.rect_filled(Rect::from_min_size(pos2(x - 0.75, y + 1.0), vec2(1.5, LINE_H - 2.0)), 0.0, theme.text);
                    }
                }
                lines.push(TextLine { y, row, lay: lays.len(), start, end: stop,
                    full_start: range.start, full_end: range.end, left, wraps_on: k + 1 < count });
                y += LINE_H;
                if lines.len() > visible {
                    lays.push(lay);
                    break 'rows;
                }
            }
            lays.push(lay);
            match doc.next_row(pos.row) {
                Ok(Some(next)) => {
                    end = next;
                    pos = TextPos { row: next, sub: 0 };
                }
                Ok(None) => {
                    end = doc.len();
                    self.at_end = true;
                    break;
                }
                Err(m) => {
                    want.push(m.0);
                    break;
                }
            }
        }
        // Sideways: as far as the widest line on screen goes (the rest of the
        // file isn't known without reading it all).
        let widest = lays.iter().flat_map(|l| (0..l.lines(None)).map(|i| l.line_range(i, None).len())).max().unwrap_or(0);
        self.hbar = !self.wrap && (widest > view_cols || self.hscroll > 0);
        if let Some(htrack) = htrack.filter(|_| self.hbar) {
            let total = widest.max(self.hscroll + view_cols);
            let max = total - view_cols;
            let fraction = if max > 0 { self.hscroll as f64 / max as f64 } else { 0.0 };
            let before = self.hscroll;
            match self.bar(ui, htrack, fraction, view_cols as f64 / total as f64, theme, true) {
                Some(ScrollTo::Fraction(f)) => self.hscroll = (f * max as f64).round() as usize,
                Some(ScrollTo::Page(n)) => {
                    let page = view_cols.saturating_sub(H_MARGIN).max(1) as i64;
                    self.hscroll = (self.hscroll as i64 + n * page).clamp(0, max as i64) as usize;
                }
                None => {}
            }
            if self.hscroll != before {
                ui.ctx().request_repaint();
            }
        }
        // Colors for the rows on screen come from another thread, for a
        // frame to come.
        let mut shown: Vec<u64> = lines.iter().map(|l| l.row).collect();
        shown.dedup();
        self.syntax.prepare(doc, &shown, want);
        // Sideways only when there is somewhere to go (the bar is shown).
        self.autoscroll(ui, p, content, self.hbar, theme);
        self.text_mouse(ui, content, char_w, &lines, &lays);
        self.a11y_text(ui, content, char_w, &lines, &lays);
        // Read ahead: a block before and after what is on screen.
        for b in doc.missing(self.top.row.saturating_sub(BLOCK as u64), end.saturating_add(BLOCK as u64)) {
            if !want.contains(&b) {
                want.push(b);
            }
        }

        let percent = (fraction * 100.0).round();
        let line = match doc.line_number(self.caret) {
            Some(n) => match doc.line_count() {
                Some(of) => format!("Line {} of {}", grouped(n), grouped(of)),
                None => format!("Line {} of ~{}", grouped(n), rough(total)),
            },
            None => format!("Line ~{} of ~{}", rough(doc.row_pos(self.caret) + 1.0), rough(total)),
        };
        let column = match text::place(doc, self.caret, None) {
            Ok(pl) => format!(", column {}", pl.col + 1),
            Err(e) => { self.wait_for_text(e, want); String::new() },
        };
        format!("{line}{column}  ·  {percent}%")
    }

    /// Keys that move the cursor in Text mode. Stops where a block has to
    /// be read first (the key is done once it is).
    fn text_ops(&mut self, doc: &mut Doc, cols: Option<usize>, visible: usize, want: &mut Vec<u64>) {
        let page = visible.saturating_sub(1).max(1) as i64;
        while let Some(&op) = self.ops.first() {
            match self.text_op(doc, op, cols, page) {
                Ok(()) => {
                    self.ops.remove(0);
                }
                Err(m) => {
                    self.wait_for_text(m, want);
                    break;
                }
            }
        }
    }

    fn text_op(&mut self, doc: &mut Doc, op: Op, cols: Option<usize>, page: i64) -> Result<(), TextError> {
        let (motion, ext) = match op {
            Op::Move(m, ext) => (m, ext),
            Op::Lines(n) => {
                self.pending += n;
                return Ok(());
            }
            Op::SelectAll => {
                self.anchor = 0;
                self.caret = doc.len();
                return Ok(());
            }
            Op::GoTo(x, line_start) => {
                let x = x.min(doc.len());
                let new = if line_start || doc.is_empty() {
                    text::line_bounds(doc, x.min(doc.len().saturating_sub(1)))?.0
                } else {
                    // At a character's start.
                    let at = text::place(doc, x, cols)?;
                    text::offset_in(doc, at.pos, at.col, cols)?
                };
                // A third of the way down the view, with what comes before above it.
                let at = text::place(doc, new, cols)?;
                let s = text::scroll(doc, at.pos, -(page / 3), cols);
                if let Some(m) = s.missing {
                    return Err(m);
                }
                (self.anchor, self.caret) = (new, new);
                self.top = s.pos;
                self.pending = 0;
                self.to_end = false;
                self.jump = None;
                self.goal = None;
                return Ok(());
            }
            Op::Copy | Op::Zoom(_) | Op::Find(..) | Op::Go => return Ok(()), // done in `file_body`
        };
        let (from, to) = self.selection();
        let caret = self.caret;
        let goal = match motion {
            Motion::Up | Motion::Down | Motion::PageUp | Motion::PageDown => {
                Some(match self.goal {
                    Some(g) => g,
                    None => text::place(doc, caret, cols)?.col,
                })
            }
            _ => None,
        };
        let new = match motion {
            // ← → without Shift end a selection at its start / end.
            Motion::Left if !ext && from < to => from,
            Motion::Right if !ext && from < to => to,
            Motion::Left => text::left(doc, caret)?,
            Motion::Right => text::right(doc, caret)?,
            Motion::WordLeft => text::word_left(doc, caret)?,
            Motion::WordRight => text::word_right(doc, caret)?,
            Motion::Up => text::vertical(doc, caret, -1, goal.unwrap_or(0), cols)?,
            Motion::Down => text::vertical(doc, caret, 1, goal.unwrap_or(0), cols)?,
            Motion::PageUp => {
                let n = text::vertical(doc, caret, -page, goal.unwrap_or(0), cols)?;
                self.pending -= page;
                n
            }
            Motion::PageDown => {
                let n = text::vertical(doc, caret, page, goal.unwrap_or(0), cols)?;
                self.pending += page;
                n
            }
            Motion::LineStart => text::line_bounds(doc, caret)?.0,
            Motion::LineEnd => text::line_bounds(doc, caret)?.1,
            Motion::Start => {
                if doc.is_empty() {
                    0
                } else {
                    text::line_bounds(doc, 0)?.0
                }
            }
            Motion::End => text::end_of_text(doc)?,
        };
        self.goal = goal;
        self.caret = new;
        if !ext {
            self.anchor = new;
        }
        self.reveal = true;
        Ok(())
    }

    /// Scrolls so that the cursor is on screen.
    fn reveal_text(&mut self, doc: &mut Doc, cols: Option<usize>, visible: usize, view_cols: usize, want: &mut Vec<u64>) {
        if self.pending != 0 || self.jump.is_some() || self.to_end {
            return; // once the view has got where it is going
        }
        let at = match text::place(doc, self.caret, cols) {
            Ok(p) => p,
            Err(m) => return self.wait_for_text(m, want),
        };
        if (at.pos.row, at.pos.sub) < (self.top.row, self.top.sub) {
            self.top = at.pos;
        } else {
            let bottom = text::scroll(doc, self.top, visible as i64 - 1, cols);
            if let Some(m) = bottom.missing {
                return self.wait_for_text(m, want);
            }
            if (at.pos.row, at.pos.sub) > (bottom.pos.row, bottom.pos.sub) {
                let s = text::scroll(doc, at.pos, 1 - visible as i64, cols);
                if let Some(m) = s.missing {
                    return self.wait_for_text(m, want);
                }
                self.top = s.pos;
            }
        }
        if cols.is_none() {
            if at.col < self.hscroll + H_MARGIN.min(self.hscroll) {
                self.hscroll = at.col.saturating_sub(H_MARGIN);
            } else if at.col + 1 > self.hscroll + view_cols {
                self.hscroll = at.col + 1 + H_MARGIN - view_cols.min(at.col + 1 + H_MARGIN);
            }
        }
        self.reveal = false;
    }

    /// Clicking places the cursor (Shift+click: selects to it), dragging
    /// selects, a double-click selects a word, a triple-click the line.
    fn text_mouse(&mut self, ui: &mut Ui, content: Rect, char_w: f32, lines: &[TextLine], lays: &[Arc<RowLayout>]) {
        let resp = ui.interact(content, egui::Id::unique(("xcmd-viewer-text", self.uid)), Sense::click_and_drag());
        if self.autoscroll.is_some() || self.swallow {
            return;
        }
        if resp.hovered() || self.selecting.is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::Text);
        }
        let (pressed, down, shift, pointer) =
            ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.modifiers.shift, i.pointer.interact_pos()));
        // The cursor position under `p` (the nearest line and column).
        let under = |p: Pos2| -> Option<(u64, usize, usize)> {
            let line = lines.iter().rev().find(|l| l.y <= p.y).or(lines.first())?;
            let lay = &lays[line.lay];
            let col = ((p.x - content.left()) / char_w).round().max(0.0) as usize;
            let last = if line.wraps_on { line.end.saturating_sub(1) } else { line.end };
            let idx = (line.left + col).clamp(line.start.min(last), last);
            Some((line.row + u64::from(lay.rel_at(idx)), line.lay, idx))
        };
        if pressed && resp.hovered() {
            if let Some((x, _, _)) = pointer.and_then(under) {
                self.caret = x;
                if !shift {
                    self.anchor = x;
                }
                self.goal = None;
                self.selecting = Some(x);
            }
        }
        if resp.double_clicked() {
            if let Some((_, li, idx)) = pointer.and_then(under) {
                let lay = &lays[li];
                let row = lines.iter().find(|l| l.lay == li).map_or(0, |l| l.row);
                let word = |c: char| c.is_alphanumeric() || c == '_';
                if lay.cells.get(idx).is_some_and(|c| word(c.ch)) {
                    let a = (0..idx).rev().take_while(|&i| word(lay.cells[i].ch)).last().unwrap_or(idx);
                    let b = (idx..lay.cells.len()).take_while(|&i| word(lay.cells[i].ch)).last().map_or(idx, |i| i + 1);
                    self.anchor = row + u64::from(lay.rel_at(a));
                    self.caret = row + u64::from(lay.rel_at(b));
                }
            }
            self.selecting = None;
        }
        if resp.triple_clicked() {
            // The line's text, not its end: copied, it pastes as one line.
            if let Some((_, li, _)) = pointer.and_then(under) {
                let lay = &lays[li];
                let row = lines.iter().find(|l| l.lay == li).map_or(0, |l| l.row);
                self.anchor = row + u64::from(lay.rel_at(0));
                self.caret = row + u64::from(lay.content);
            }
            self.selecting = None;
        }
        if self.selecting.is_some() {
            if !down {
                self.selecting = None;
            } else if let Some(p) = pointer {
                if let Some((x, _, _)) = under(p) {
                    self.caret = x;
                }
                // Out of the view: it scrolls along.
                if p.y < content.top() {
                    self.pending -= 1;
                } else if p.y > content.bottom() {
                    self.pending += 1;
                }
                if !self.wrap {
                    if p.x > content.right() {
                        self.hscroll += 1;
                    } else if p.x < content.left() {
                        self.hscroll = self.hscroll.saturating_sub(1);
                    }
                }
                ui.ctx().request_repaint();
            }
        }
    }

    /// The middle button: pressed over the text, scrolls towards where the
    /// mouse is (`sideways` too, for text that isn't wrapped), faster the
    /// further it is. Let go after moving, it stops; a click without moving
    /// keeps it on until the next click or key.
    fn autoscroll(&mut self, ui: &mut Ui, p: &egui::Painter, content: Rect, sideways: bool, theme: &Theme) {
        let (middle_pressed, middle_released, pressed, any_down, pos, dt) = ui.input(|i| {
            (
                i.pointer.button_pressed(egui::PointerButton::Middle),
                i.pointer.button_released(egui::PointerButton::Middle),
                i.pointer.any_pressed(),
                i.pointer.any_down(),
                i.pointer.latest_pos(),
                i.stable_dt.min(0.1),
            )
        });
        if self.swallow && !any_down {
            self.swallow = false;
        }
        let Some(a) = &mut self.autoscroll else {
            let over = pos.is_some_and(|p| content.contains(p)) && ui.rect_contains_pointer(content) && self.enc_menu.is_none();
            if middle_pressed && over && self.selecting.is_none() {
                self.autoscroll =
                    Some(Autoscroll { origin: pos.unwrap_or_default(), since: Instant::now(), held: true, moved: false, acc: Vec2::ZERO });
                ui.ctx().request_repaint();
            }
            return;
        };
        if !a.held && pressed {
            self.autoscroll = None;
            self.swallow = true;
            return;
        }
        let d = pos.map_or(Vec2::ZERO, |p| p - a.origin);
        let d = if sideways { d } else { vec2(0.0, d.y) };
        a.moved |= d.length() > AUTO_STILL;
        if a.held && middle_released {
            if a.moved || a.since.elapsed() > Duration::from_millis(400) {
                self.autoscroll = None;
                return;
            }
            a.held = false;
        }
        // Lines (columns) a second: a little at first, a lot far away.
        let speed = |d: f32, unit: f32| {
            let e = (d.abs() - AUTO_STILL).max(0.0) / unit;
            d.signum() * (4.0 * e + 0.25 * e * e)
        };
        a.acc += vec2(speed(d.x, LINE_H) * 2.0, speed(d.y, LINE_H)) * dt;
        let (down, right) = (a.acc.y.trunc(), a.acc.x.trunc());
        a.acc -= vec2(right, down);
        let origin = a.origin;
        self.pending += down as i64;
        if right != 0.0 {
            self.hscroll = (self.hscroll as i64 + right as i64).max(0) as usize;
        }
        ui.ctx().request_repaint();

        // Where it was pressed (as in the panels); the pointer shows the way.
        crate::panel::autoscroll_marker(p, origin, sideways, theme);
        let icon = if d.length() <= AUTO_STILL {
            if sideways {
                CursorIcon::AllScroll
            } else {
                CursorIcon::ResizeVertical
            }
        } else if d.y.abs() >= d.x.abs() {
            if d.y < 0.0 {
                CursorIcon::ResizeNorth
            } else {
                CursorIcon::ResizeSouth
            }
        } else if d.x < 0.0 {
            CursorIcon::ResizeWest
        } else {
            CursorIcon::ResizeEast
        };
        ui.ctx().set_cursor_icon(icon);
    }

    /// For screen readers: the lines on screen as a read-only document, one
    /// text run each, with the cursor and the selection in it.
    fn a11y_text(&mut self, ui: &mut Ui, content: Rect, char_w: f32, lines: &[TextLine], lays: &[Arc<RowLayout>]) {
        if !a11y_on(ui.ctx()) {
            self.body_node = Some(egui::Id::unique(("xcmd-viewer-text", self.uid)));
            return;
        }
        // A line's cells: a part of its row when wrapped, else all of it
        // (scrolled sideways or not, a line is read whole).
        let span = |l: &TextLine| if self.wrap { (l.start, l.end) } else { (l.full_start, l.full_end) };
        let mut runs: Vec<(Rect, u64, String)> = Vec::new();
        for l in lines {
            let lay = &lays[l.lay];
            let (a, b) = span(l);
            let mut text: String = lay.cells[a..b].iter().map(|c| c.ch).collect();
            if !l.wraps_on && lay.len > lay.content {
                text.push('\n');
            }
            let x = content.left() + (a as f32 - l.left as f32) * char_w;
            let r = Rect::from_min_size(pos2(x, l.y), vec2((b - a).max(1) as f32 * char_w, LINE_H));
            runs.push((r, l.row, text));
        }
        // Where an offset is: a line on screen, and a character in it.
        let at = |x: u64| -> (usize, usize) {
            let mut best = (0, 0);
            for (i, l) in lines.iter().enumerate() {
                if x < l.row {
                    return best;
                }
                let lay = &lays[l.lay];
                let (a, b) = span(l);
                let in_row = x < l.row + u64::from(lay.len) || i + 1 == lines.len();
                let c = lay.index_of((x - l.row).min(u64::from(lay.content)) as u32);
                if in_row && (c < b || (c == b && !l.wraps_on)) {
                    return (i, c.clamp(a, b) - a);
                }
                best = (i, b - a);
            }
            best
        };
        let (anchor, focus) = (at(self.anchor), at(self.caret));
        let name = format!("{}, Text", self.shown_name());
        self.a11y_document(ui, egui::Id::unique(("xcmd-viewer-text", self.uid)), content, &name, &runs, char_w, anchor, focus);
    }

    /// The node of the text or the bytes (`id`, the mouse's widget there),
    /// its runs (where, the offset they start at, the text), and the cursor
    /// and the selection's other end (a run, a character in it).
    #[allow(clippy::too_many_arguments)]
    fn a11y_document(
        &mut self,
        ui: &mut Ui,
        id: egui::Id,
        content: Rect,
        name: &str,
        runs: &[(Rect, u64, String)],
        char_w: f32,
        anchor: (usize, usize),
        focus: (usize, usize),
    ) {
        use egui::accesskit::{Role, TextPosition, TextSelection};
        self.body_node = Some(id);
        let run_id = |i: usize| id.with(("run", i));
        // A line longer than a run can be: in pieces, one after another.
        let mut pieces: Vec<(Rect, String)> = Vec::new();
        let mut first: Vec<(usize, usize)> = Vec::new(); // each line's first piece, and how many
        for (r, _, text) in runs {
            let chars: Vec<char> = text.chars().collect();
            let n = chars.len().div_ceil(RUN_MAX).max(1);
            first.push((pieces.len(), n));
            for k in 0..n {
                let part: String = chars[(k * RUN_MAX).min(chars.len())..((k + 1) * RUN_MAX).min(chars.len())].iter().collect();
                let x = r.left() + (k * RUN_MAX) as f32 * char_w;
                let w = (part.chars().count().max(1)) as f32 * char_w;
                pieces.push((Rect::from_min_size(pos2(x, r.top()), vec2(w, r.height())), part));
            }
        }
        // A line and a character in it: a piece and a character in that.
        let piece_of = |(line, c): (usize, usize)| {
            let (start, n) = first[line];
            let k = (c / RUN_MAX).min(n - 1);
            (start + k, c - k * RUN_MAX)
        };
        let ctx = ui.ctx().clone();
        ctx.accesskit_node_builder(id, |b| {
            b.set_role(Role::Document);
            b.set_read_only();
            b.set_label(name);
            b.set_bounds(ak(content));
            if !runs.is_empty() {
                let pos = |at: (usize, usize)| {
                    let (p, c) = piece_of(at);
                    TextPosition { node: egui::accesskit::NodeId::from(run_id(p).value()), character_index: c }
                };
                b.set_text_selection(TextSelection { anchor: pos(anchor), focus: pos(focus) });
            }
        });
        a11y_inside(ui, id, |ui| {
            for (i, (r, text)) in pieces.iter().enumerate() {
                ui.interact(*r, run_id(i), Sense::hover());
                ak_run(&ctx, run_id(i), *r, text, None, char_w);
            }
        });
    }

    /// The file's name, or the note's title.
    fn shown_name(&self) -> String {
        match &self.target {
            Target::File { name, .. } | Target::RemoteFile { name, .. } => name.clone(),
            Target::Note { title, .. } => title.clone(),
            Target::Nothing => String::new(),
        }
    }

    fn is_csv(&self) -> bool {
        self.shown_name().rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("csv"))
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
        self.hex_ops(len, bpr as u64, visible);
        if let Some(x) = self.jump.take() {
            self.hex_top = x / bpr as u64;
        }
        if self.to_end {
            self.hex_top = max_top;
            self.to_end = false;
        }
        self.hex_top = (self.hex_top as i64 + self.pending).clamp(0, max_top as i64) as u64;
        self.pending = 0;
        self.at_end = self.hex_top >= max_top;
        let last = len.saturating_sub(1);
        if self.reveal {
            let row = self.caret.min(last) / bpr as u64;
            if row < self.hex_top {
                self.hex_top = row;
            } else if row >= self.hex_top + visible as u64 {
                self.hex_top = (row + 1).saturating_sub(visible as u64).min(max_top);
            }
            self.reveal = false;
        }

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
        // Where byte `i` of a row is in the hex column, in characters.
        let hex_col = |i: usize| i * 3 + i / 8;
        let first = self.hex_top * bpr as u64;
        let (sel_from, sel_to) = self.selection();
        let sel_color = if self.focused { theme.selection } else { inactive_selection(theme) };
        let blink_on = self.shows_caret() && crate::caret::visible(ui.ctx(), (self.uid, self.caret, self.anchor, self.mode));
        let caret = (blink_on && len > 0).then_some(self.caret.min(last));
        let mark_color = mark_color(theme);
        let marks = self.marks(doc, first, (visible as u64 + 1) * bpr as u64);
        let is_match = self.current_match().is_some();
        // For screen readers: the rows as shown, evenly spaced.
        let a11y = a11y_on(ui.ctx());
        let mut ak_rows: Vec<(Rect, u64, String)> = Vec::new();
        let hex_w = bpr * 3 + bpr / 8 + 1;
        let mut y = content.top();
        for r in 0..=visible as u64 {
            let off = first + r * bpr as u64;
            if off >= len {
                break;
            }
            let n = (bpr as u64).min(len - off) as usize;
            // The selection: behind the hex digits (joined within a group of
            // 8) and the characters.
            for i in 0..n {
                let b = off + i as u64;
                let marked = marks.iter().any(|&(ma, mb)| b >= ma && b < mb);
                if marked && !(b >= sel_from && b < sel_to) {
                    let joined = i + 1 < n && marks.iter().any(|&(ma, mb)| b + 1 >= ma && b + 1 < mb) && (i + 1) % 8 != 0;
                    let w = if joined { 3.0 } else { 2.0 };
                    let x = hex_x + hex_col(i) as f32 * char_w;
                    theme.text_band(p, Rect::from_min_size(pos2(x, y), vec2(w * char_w, LINE_H)), 0.0, mark_color);
                    let x = chars_x + i as f32 * char_w;
                    theme.text_band(p, Rect::from_min_size(pos2(x, y), vec2(char_w, LINE_H)), 0.0, mark_color);
                }
                if b >= sel_from && b < sel_to {
                    let joined = i + 1 < n && b + 1 < sel_to && (i + 1) % 8 != 0;
                    let w = if joined { 3.0 } else { 2.0 };
                    let x = hex_x + hex_col(i) as f32 * char_w;
                    theme.text_band(p, Rect::from_min_size(pos2(x, y), vec2(w * char_w, LINE_H)), 0.0, sel_color);
                    let x = chars_x + i as f32 * char_w;
                    theme.text_band(p, Rect::from_min_size(pos2(x, y), vec2(char_w, LINE_H)), 0.0, sel_color);
                }
            }
            // The current match: outlined, in both columns.
            if is_match && sel_from < off + n as u64 && sel_to > off {
                let a = (sel_from.max(off) - off) as usize;
                let b = (sel_to.min(off + n as u64) - off) as usize;
                let hex = Rect::from_min_max(pos2(hex_x + hex_col(a) as f32 * char_w, y), pos2(hex_x + (hex_col(b - 1) + 2) as f32 * char_w, y + LINE_H));
                let chars = Rect::from_min_max(pos2(chars_x + a as f32 * char_w, y), pos2(chars_x + b as f32 * char_w, y + LINE_H));
                p.rect_stroke(hex.expand2(vec2(1.0, 0.0)), 2.0, match_stroke(theme), egui::StrokeKind::Inside);
                p.rect_stroke(chars, 2.0, match_stroke(theme), egui::StrokeKind::Inside);
            }
            p.text(pos2(content.left(), y + TEXT_MID), Align2::LEFT_CENTER, format!("{off:0digits$X}"), font.clone(), theme.muted);
            match doc.bytes(off, off + n as u64) {
                Ok(bytes) => {
                    let mut hex = String::with_capacity(bpr * 3 + bpr / 8);
                    for (i, b) in bytes.iter().enumerate() {
                        if i > 0 && i % 8 == 0 {
                            hex.push(' ');
                        }
                        hex.push_str(&format!("{b:02X} "));
                    }
                    let chars: String = bytes.iter().map(|&b| if (0x20..0x7F).contains(&b) { b as char } else { '.' }).collect();
                    if a11y {
                        let line = format!("{off:0digits$X}  {hex:hex_w$}{chars}\n");
                        ak_rows.push((Rect::from_min_size(pos2(content.left(), y), vec2(content.width(), LINE_H)), off, line));
                    }
                    p.text(pos2(hex_x, y + TEXT_MID), Align2::LEFT_CENTER, hex, font.clone(), theme.text);
                    p.text(pos2(chars_x, y + TEXT_MID), Align2::LEFT_CENTER, chars, font.clone(), theme.muted);
                }
                Err(m) => {
                    if !want.contains(&m.0) {
                        want.push(m.0);
                    }
                    p.text(pos2(hex_x, y + TEXT_MID), Align2::LEFT_CENTER, "…", font.clone(), theme.faint);
                }
            }
            // The cursor: a box round its byte, bolder in the column it is in.
            if let Some(c) = caret.filter(|&c| c >= off && c < off + n as u64) {
                let i = (c - off) as usize;
                let hex_box = Rect::from_min_size(pos2(hex_x + hex_col(i) as f32 * char_w - 1.0, y), vec2(2.0 * char_w + 2.0, LINE_H));
                let char_box = Rect::from_min_size(pos2(chars_x + i as f32 * char_w, y), vec2(char_w, LINE_H));
                let (strong, weak) = if self.in_chars { (char_box, hex_box) } else { (hex_box, char_box) };
                p.rect_stroke(strong, 2.0, Stroke::new(1.5_f32, theme.text), egui::StrokeKind::Inside);
                p.rect_stroke(weak, 2.0, Stroke::new(1.0_f32, theme.faint), egui::StrokeKind::Inside);
            }
            y += LINE_H;
        }
        self.autoscroll(ui, p, content, false, theme);
        self.hex_mouse(ui, content, char_w, hex_x, chars_x, first, bpr, len);
        if a11y {
            // A byte in a row: its hex digits (or, there, its character).
            let col = |i: usize| if self.in_chars { digits + 2 + hex_w + i } else { digits + 2 + hex_col(i) };
            let at = |x: u64| -> (usize, usize) {
                let Some(&(_, off0, _)) = ak_rows.first() else { return (0, 0) };
                if x < off0 {
                    return (0, 0);
                }
                let r = ((x - off0) / bpr as u64) as usize;
                match ak_rows.get(r) {
                    Some(_) => (r, col((x - off0) as usize % bpr)),
                    // Past the last row on screen: its end.
                    None => (ak_rows.len() - 1, ak_rows[ak_rows.len() - 1].2.chars().count() - 1),
                }
            };
            let (anchor, focus) = (at(self.anchor), at(self.caret));
            let name = format!("{}, Hex", self.shown_name());
            self.a11y_document(ui, egui::Id::unique(("xcmd-viewer-hex", self.uid)), content, &name, &ak_rows, char_w, anchor, focus);
        }
        let end = first + (visible as u64 + 1) * bpr as u64;
        for b in doc.missing(first.saturating_sub(BLOCK as u64), end.saturating_add(BLOCK as u64).min(len)) {
            if !want.contains(&b) {
                want.push(b);
            }
        }
        let percent = (fraction * 100.0).round();
        let at = self.caret.min(last);
        format!("Offset {at:X} of {len:X}  ·  {percent}%")
    }

    /// Keys that move the cursor in Hex mode: a byte at a time (with Shift,
    /// up to just after the last byte, so it can be selected too).
    fn hex_ops(&mut self, len: u64, bpr: u64, visible: usize) {
        let page = visible.saturating_sub(1).max(1) as i64;
        let last = len.saturating_sub(1);
        for op in std::mem::take(&mut self.ops) {
            let (motion, ext) = match op {
                Op::Move(m, ext) => (m, ext),
                Op::Lines(n) => {
                    self.pending += n;
                    continue;
                }
                Op::SelectAll => {
                    self.anchor = 0;
                    self.caret = len;
                    continue;
                }
                Op::GoTo(x, _) => {
                    let new = x.min(last);
                    (self.anchor, self.caret) = (new, new);
                    let row = new / bpr;
                    self.hex_top = row.saturating_sub(visible as u64 / 3);
                    self.pending = 0;
                    self.to_end = false;
                    continue;
                }
                Op::Copy | Op::Zoom(_) | Op::Find(..) | Op::Go => continue,
            };
            let limit = if ext { len } else { last };
            let (from, to) = self.selection();
            let c = self.caret;
            let row = c - c % bpr;
            let new = match motion {
                Motion::Left if !ext && from < to => from,
                Motion::Right if !ext && from < to => to.min(last),
                Motion::Left => c.saturating_sub(1),
                Motion::Right => (c + 1).min(limit),
                // The group's start; at it, the one before.
                Motion::WordLeft => c.saturating_sub(1) / 8 * 8,
                Motion::WordRight => ((c / 8 + 1) * 8).min(limit),
                Motion::Up => c.saturating_sub(bpr),
                Motion::Down => (c + bpr).min(limit),
                Motion::PageUp => {
                    self.pending -= page;
                    c.saturating_sub(bpr * page as u64)
                }
                Motion::PageDown => {
                    self.pending += page;
                    (c + bpr * page as u64).min(limit)
                }
                Motion::LineStart => row,
                Motion::LineEnd => (row + bpr - u64::from(!ext)).min(limit),
                Motion::Start => 0,
                Motion::End => limit,
            };
            self.caret = new;
            if !ext {
                self.anchor = new;
            }
            self.goal = None;
            self.reveal = true;
        }
    }

    /// Clicking a byte (in either column) puts the cursor on it; dragging
    /// selects the bytes from there to the one under the mouse.
    #[allow(clippy::too_many_arguments)]
    fn hex_mouse(&mut self, ui: &mut Ui, content: Rect, char_w: f32, hex_x: f32, chars_x: f32, first: u64, bpr: usize, len: u64) {
        let resp = ui.interact(content, egui::Id::unique(("xcmd-viewer-hex", self.uid)), Sense::click_and_drag());
        if len == 0 || self.autoscroll.is_some() || self.swallow {
            return;
        }
        let (pressed, down, shift, pointer) =
            ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.modifiers.shift, i.pointer.interact_pos()));
        // The byte under `p`, and whether it is in the characters' column.
        let under = |p: Pos2| -> (u64, bool) {
            let r = (((p.y - content.top()) / LINE_H).floor().max(0.0)) as u64;
            let in_chars = p.x >= chars_x - char_w;
            let i = if in_chars {
                ((p.x - chars_x) / char_w).floor().max(0.0) as usize
            } else {
                let col = (p.x - hex_x) / char_w;
                (0..bpr).find(|&i| col < (i * 3 + i / 8) as f32 + 2.5).unwrap_or(bpr - 1)
            };
            ((first + r * bpr as u64 + i.min(bpr - 1) as u64).min(len - 1), in_chars)
        };
        if pressed && resp.hovered() {
            if let Some(p) = pointer {
                let (b, in_chars) = under(p);
                self.in_chars = in_chars;
                let origin = if shift { self.anchor } else { b };
                self.selecting = Some(origin);
                self.caret = b;
                self.anchor = origin;
            }
        }
        if resp.triple_clicked() {
            // The row's bytes.
            if let Some(p) = pointer {
                let row = under(p).0 / bpr as u64 * bpr as u64;
                (self.anchor, self.caret) = (row, (row + bpr as u64).min(len));
            }
            self.selecting = None;
        }
        let Some(origin) = self.selecting else { return };
        if !down {
            self.selecting = None;
            return;
        }
        let Some(p) = pointer else { return };
        let (b, _) = under(p);
        // Both ends selected, whichever way it goes.
        if b > origin {
            (self.anchor, self.caret) = (origin, b + 1);
        } else if b < origin {
            (self.anchor, self.caret) = ((origin + 1).min(len), b);
        } else if !shift {
            (self.anchor, self.caret) = (origin, origin);
        }
        if p.y < content.top() {
            self.pending -= 1;
        } else if p.y > content.bottom() {
            self.pending += 1;
        }
        ui.ctx().request_repaint();
    }

    /// Draws the scrollbar with its thumb `fraction` of the way down and
    /// `thumb` of the track long; returns what the mouse asked for.
    fn scrollbar(&mut self, ui: &mut Ui, track: Rect, fraction: f64, thumb: f64, theme: &Theme) -> Option<ScrollTo> {
        self.bar(ui, track, fraction, thumb, theme, false)
    }

    /// A scrollbar, down the side or (`across`) along the bottom.
    fn bar(&mut self, ui: &mut Ui, track: Rect, fraction: f64, thumb: f64, theme: &Theme, across: bool) -> Option<ScrollTo> {
        let mut grab = if across { self.hgrab } else { self.grab };
        if thumb >= 1.0 && grab.is_none() {
            return None; // all of it fits
        }
        let id = egui::Id::unique(("xcmd-viewer-scrollbar", self.uid, across));
        // Along the bar's length.
        let (start, len) = if across { (track.left(), track.width()) } else { (track.top(), track.height()) };
        let along = |p: Pos2| if across { p.x } else { p.y };
        let thumb_len = (len * thumb as f32).max(MIN_THUMB).min(len);
        let room = (len - thumb_len).max(1.0);
        let resp = ui.interact(track, id, Sense::click_and_drag());
        ui.ctx().accesskit_node_builder(id, |b| {
            use egui::accesskit::{Orientation, Role};
            b.set_role(Role::ScrollBar);
            b.set_label(if across { "Scroll sideways" } else { "Scroll" });
            b.set_orientation(if across { Orientation::Horizontal } else { Orientation::Vertical });
            b.set_min_numeric_value(0.0);
            b.set_max_numeric_value(100.0);
            b.set_numeric_value((fraction * 100.0).round());
            b.set_bounds(ak(track));
        });
        let pointer = resp.interact_pointer_pos();
        // Not dragging: the thumb eases to where the text is (the estimate
        // can change as blocks are read). Dragging: it is where the mouse
        // put it, and the easing follows at once, so letting go doesn't send
        // the thumb back to where the drag began.
        let eased = ui.ctx().animate_value_with_time(id.with("thumb"), fraction as f32, if grab.is_some() { 0.0 } else { crate::system::motion(0.12) });
        let shown = if grab.is_some() { fraction as f32 } else { eased };
        let thumb_rect = |f: f32| {
            if across {
                Rect::from_min_size(pos2(track.left() + room * f, track.top() + 2.0), vec2(thumb_len, track.height() - 4.0))
            } else {
                Rect::from_min_size(pos2(track.left() + 2.0, track.top() + room * f), vec2(track.width() - 4.0, thumb_len))
            }
        };
        let thumb_start = |r: Rect| if across { r.left() } else { r.top() };
        let thumb_end = |r: Rect| if across { r.right() } else { r.bottom() };
        let mut out = None;
        if resp.drag_started() {
            if let Some(p) = pointer {
                let r = thumb_rect(shown);
                // Grabbed on the thumb: it keeps that spot under the pointer.
                // Elsewhere: the thumb's middle jumps there.
                grab = Some(if r.contains(p) { along(p) - thumb_start(r) } else { thumb_len / 2.0 });
            }
        }
        let mut drawn = shown;
        if let (Some(g), Some(p)) = (grab, pointer) {
            if resp.dragged() {
                let f = ((along(p) - g - start) / room).clamp(0.0, 1.0);
                drawn = f;
                if (f - fraction as f32).abs() > 1e-6 {
                    out = Some(ScrollTo::Fraction(f as f64));
                }
            }
        }
        if !resp.dragged() && !resp.drag_started() {
            grab = None;
            if resp.clicked() {
                if let Some(p) = pointer {
                    let r = thumb_rect(shown);
                    if along(p) < thumb_start(r) {
                        out = Some(ScrollTo::Page(-1));
                    } else if along(p) > thumb_end(r) {
                        out = Some(ScrollTo::Page(1));
                    }
                }
            }
        }
        let hot = resp.hovered() || grab.is_some();
        if hot {
            ui.ctx().set_cursor_icon(CursorIcon::Default);
        }
        let color = if grab.is_some() {
            theme.muted
        } else if hot {
            theme.faint
        } else {
            thumb_color(theme)
        };
        let color = if self.see_through && theme.high_contrast.is_none() { color.gamma_multiply(0.5) } else { color };
        ui.painter().rect_filled(thumb_rect(drawn), 4.0, color);
        if grab.is_some() || (shown - fraction as f32).abs() > 1e-4 {
            ui.ctx().request_repaint();
        }
        if across {
            self.hgrab = grab;
        } else {
            self.grab = grab;
        }
        out
    }
}

/// A button in the header: `w` wide, its right edge at `x` (which moves on
/// to the left of it), centered on `y`. Returns where it is and whether it
/// was clicked.
#[allow(clippy::too_many_arguments)]
pub(crate) fn header_button(ui: &mut Ui, theme: &Theme, id: egui::Id, x: &mut f32, y: f32, w: f32, on: bool, enabled: bool, tip: &str, kind: Ak) -> (Rect, bool) {
    let r = Rect::from_min_size(pos2(*x - w, y - 12.0), vec2(w, 24.0));
    *x -= w + 4.0;
    let resp = ui.interact(r, id, if enabled { Sense::click() } else { Sense::hover() });
    ak_button(ui.ctx(), id, r, tip, kind, enabled);
    if on {
        draw_on(ui.painter(), r, theme);
    } else if enabled && resp.hovered() {
        ui.painter().rect_filled(r, 5.0, theme.hover);
    }
    let clicked = enabled && resp.clicked();
    crate::dialog::on_hover_keys(resp, theme, tip);
    (r, clicked)
}

/// The editing keys of a one-line field: Backspace, Delete (with Ctrl, a
/// word), ← → Home End (with Shift, selecting; with Ctrl, by words), Ctrl+A.
/// `Some(changed)` if it was one of them.
pub(crate) fn edit_key(e: &mut LineEdit, key: Key, m: Modifiers) -> Option<bool> {
    let word = m.command;
    let before = e.text().to_owned();
    match key {
        Key::Backspace => {
            if word {
                e.delete_word_left();
            } else {
                e.backspace();
            }
        }
        Key::Delete => {
            if word {
                e.delete_word_right();
            } else {
                e.delete();
            }
        }
        Key::A if m.command => e.select_all(),
        Key::ArrowLeft if word => e.word_left(m.shift),
        Key::ArrowLeft => e.left(m.shift),
        Key::ArrowRight if word => e.word_right(m.shift),
        Key::ArrowRight => e.right(m.shift),
        Key::Home => e.home(m.shift),
        Key::End => e.end(m.shift),
        _ => return None,
    }
    Some(e.text() != before)
}

/// The folder part of a path (local or a plugin's): up to its last `/` or `\\`.
fn parent_of(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rfind(['/', '\\']) {
        // Keep a root's separator: "C:\\", "/".
        Some(i) if trimmed[..i].is_empty() || trimmed[..i].ends_with(':') => &trimmed[..=i],
        Some(i) => &trimmed[..i],
        None => "",
    }
}

fn viewer_languages() -> &'static [String] {
    static LANGUAGES: OnceLock<Vec<String>> = OnceLock::new();
    LANGUAGES.get_or_init(|| {
        let mut languages = highlight::languages();
        languages.sort_by_cached_key(|language| language_label(language).to_lowercase());
        languages
    })
}

fn language_matches(query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    let languages = viewer_languages();
    let mut matches = Vec::new();
    if "automatic".contains(&query) {
        matches.push(0);
    }
    if "plain text".contains(&query) || "plaintext".contains(&query) {
        matches.push(1);
    }
    matches.extend(languages.iter().enumerate().filter_map(|(i, language)| {
        (language.contains(&query) || language_label(language).to_lowercase().contains(&query)).then_some(i + 2)
    }));
    matches
}

fn language_label(language: &str) -> String {
    known_language_label(language).map_or_else(
        || {
            let readable = language.replace('-', " ");
            let mut chars = readable.chars();
            chars.next().map_or_else(String::new, |first| first.to_uppercase().collect::<String>() + chars.as_str())
        },
        str::to_owned,
    )
}

/// Display names for the bundled TextMate grammar IDs.
fn known_language_label(language: &str) -> Option<&'static str> {
    match language {
        "plaintext" => Some("Plain Text"),
        "smithy" => Some("Smithy"),
        "abap" => Some("ABAP"),
        "actionscript-3" => Some("ActionScript 3"),
        "ada" => Some("Ada"),
        "ahk" => Some("AutoHotkey"),
        "ahk2" => Some("AutoHotkey 2"),
        "angular-expression" => Some("Angular Expression"),
        "angular-html" => Some("Angular HTML"),
        "angular-inline-style" => Some("Angular Inline Style"),
        "angular-inline-template" => Some("Angular Inline Template"),
        "angular-let-declaration" => Some("Angular Let Declaration"),
        "angular-template" => Some("Angular Template"),
        "angular-template-blocks" => Some("Angular Template Blocks"),
        "angular-ts" => Some("Angular TypeScript"),
        "apache" => Some("Apache Config"),
        "apex" => Some("Apex"),
        "apl" => Some("APL"),
        "applescript" => Some("AppleScript"),
        "ara" => Some("Ara"),
        "asciidoc" => Some("AsciiDoc"),
        "asm" => Some("Assembly"),
        "astro" => Some("Astro"),
        "awk" => Some("AWK"),
        "ballerina" => Some("Ballerina"),
        "bat" => Some("Batch File"),
        "beancount" => Some("Beancount"),
        "berry" => Some("Berry"),
        "bibtex" => Some("BibTeX"),
        "bicep" => Some("Bicep"),
        "bird2" => Some("BIRD 2 Configuration"),
        "blade" => Some("Blade"),
        "bsl" => Some("1C (Enterprise)"),
        "c" => Some("C"),
        "c3" => Some("C3"),
        "cadence" => Some("Cadence"),
        "cairo" => Some("Cairo"),
        "chapel" => Some("Chapel"),
        "clarity" => Some("Clarity"),
        "clojure" => Some("Clojure"),
        "cmake" => Some("CMake"),
        "cobol" => Some("COBOL"),
        "codeowners" => Some("CODEOWNERS"),
        "codeql" => Some("CodeQL"),
        "coffee" => Some("CoffeeScript"),
        "common-lisp" => Some("Common Lisp"),
        "coq" => Some("Coq / Rocq"),
        "cpp" => Some("C++"),
        "cpp-macro" => Some("C++ Macro"),
        "crystal" => Some("Crystal"),
        "csharp" => Some("C#"),
        "css" => Some("CSS"),
        "csv" => Some("CSV"),
        "cue" => Some("CUE"),
        "cypher" => Some("Cypher"),
        "d" => Some("D"),
        "dart" => Some("Dart"),
        "dax" => Some("DAX"),
        "desktop" => Some("Desktop Entry"),
        "diff" => Some("Diff"),
        "docker" => Some("Dockerfile"),
        "dotenv" => Some("dotenv"),
        "dream-maker" => Some("Dream Maker"),
        "edge" => Some("Edge"),
        "elixir" => Some("Elixir"),
        "elm" => Some("Elm"),
        "emacs-lisp" => Some("Emacs Lisp"),
        "erb" => Some("ERB"),
        "erlang" => Some("Erlang"),
        "es-tag-css" => Some("JavaScript CSS Tagged Template"),
        "es-tag-glsl" => Some("JavaScript GLSL Tagged Template"),
        "es-tag-html" => Some("JavaScript HTML Tagged Template"),
        "es-tag-sql" => Some("JavaScript SQL Tagged Template"),
        "es-tag-xml" => Some("JavaScript XML Tagged Template"),
        "fennel" => Some("Fennel"),
        "fish" => Some("Fish"),
        "fluent" => Some("Fluent"),
        "fortran-fixed-form" => Some("Fortran (Fixed Form)"),
        "fortran-free-form" => Some("Fortran (Free Form)"),
        "fsharp" => Some("F#"),
        "gdresource" => Some("Godot Resource"),
        "gdscript" => Some("GDScript"),
        "gdshader" => Some("Godot Shader"),
        "genie" => Some("Genie"),
        "gherkin" => Some("Gherkin"),
        "git-commit" => Some("Git Commit Message"),
        "git-rebase" => Some("Git Rebase Message"),
        "gleam" => Some("Gleam"),
        "glimmer-js" => Some("Glimmer JavaScript"),
        "glimmer-ts" => Some("Glimmer TypeScript"),
        "glsl" => Some("GLSL"),
        "gn" => Some("GN"),
        "gnuplot" => Some("Gnuplot"),
        "go" => Some("Go"),
        "graphql" => Some("GraphQL"),
        "groovy" => Some("Groovy"),
        "hack" => Some("Hack"),
        "haml" => Some("Haml"),
        "handlebars" => Some("Handlebars"),
        "haskell" => Some("Haskell"),
        "haxe" => Some("Haxe"),
        "hcl" => Some("HashiCorp HCL"),
        "hjson" => Some("Hjson"),
        "hlsl" => Some("HLSL"),
        "html" => Some("HTML"),
        "html-derivative" => Some("HTML (Derivative)"),
        "http" => Some("HTTP"),
        "hurl" => Some("Hurl"),
        "hxml" => Some("HXML"),
        "hy" => Some("Hy"),
        "imba" => Some("Imba"),
        "ini" => Some("INI"),
        "java" => Some("Java"),
        "javascript" => Some("JavaScript"),
        "jinja" => Some("Jinja"),
        "jinja-html" => Some("Jinja HTML"),
        "jison" => Some("Jison"),
        "json" => Some("JSON"),
        "json5" => Some("JSON5"),
        "jsonc" => Some("JSON with Comments"),
        "jsonl" => Some("JSON Lines"),
        "jsonnet" => Some("Jsonnet"),
        "jssm" => Some("JSSM"),
        "jsx" => Some("JSX"),
        "julia" => Some("Julia"),
        "just" => Some("Just"),
        "kdl" => Some("KDL"),
        "kotlin" => Some("Kotlin"),
        "kusto" => Some("Kusto"),
        "latex" => Some("LaTeX"),
        "lean" => Some("Lean"),
        "less" => Some("Less"),
        "liquid" => Some("Liquid"),
        "llvm" => Some("LLVM IR"),
        "log" => Some("Log"),
        "logo" => Some("Logo"),
        "lua" => Some("Lua"),
        "luau" => Some("Luau"),
        "make" => Some("Makefile"),
        "markdown" => Some("Markdown"),
        "markdown-nix" => Some("Markdown (Nix)"),
        "markdown-vue" => Some("Markdown (Vue)"),
        "marko" => Some("Marko"),
        "matlab" => Some("MATLAB"),
        "mdc" => Some("MDC"),
        "mdx" => Some("MDX"),
        "mermaid" => Some("Mermaid"),
        "mipsasm" => Some("MIPS Assembly"),
        "mojo" => Some("Mojo"),
        "moonbit" => Some("MoonBit"),
        "move" => Some("Move"),
        "narrat" => Some("Narrat"),
        "nextflow" => Some("Nextflow"),
        "nextflow-groovy" => Some("Nextflow Groovy"),
        "nginx" => Some("Nginx"),
        "nim" => Some("Nim"),
        "nix" => Some("Nix"),
        "nsis" => Some("NSIS"),
        "nushell" => Some("Nushell"),
        "objective-c" => Some("Objective-C"),
        "objective-cpp" => Some("Objective-C++"),
        "ocaml" => Some("OCaml"),
        "odin" => Some("Odin"),
        "openscad" => Some("OpenSCAD"),
        "org" => Some("Org Mode"),
        "pascal" => Some("Pascal"),
        "perl" => Some("Perl"),
        "php" => Some("PHP"),
        "pkl" => Some("Pkl"),
        "plsql" => Some("PL/SQL"),
        "po" => Some("Gettext PO"),
        "polar" => Some("Polar"),
        "postcss" => Some("PostCSS"),
        "powerquery" => Some("Power Query"),
        "powershell" => Some("PowerShell"),
        "prisma" => Some("Prisma"),
        "prolog" => Some("Prolog"),
        "proto" => Some("Protocol Buffers"),
        "pug" => Some("Pug"),
        "puppet" => Some("Puppet"),
        "purescript" => Some("PureScript"),
        "python" => Some("Python"),
        "qml" => Some("QML"),
        "qmldir" => Some("QML Directory"),
        "qss" => Some("Qt Style Sheets"),
        "r" => Some("R"),
        "racket" => Some("Racket"),
        "raku" => Some("Raku"),
        "razor" => Some("ASP.NET Razor"),
        "rbs" => Some("RBS"),
        "reg" => Some("Windows Registry Script"),
        "regexp" => Some("Regular Expression"),
        "rel" => Some("Rel"),
        "riscv" => Some("RISC-V"),
        "ron" => Some("RON"),
        "rosmsg" => Some("ROS Interface"),
        "rst" => Some("reStructuredText"),
        "ruby" => Some("Ruby"),
        "rust" => Some("Rust"),
        "sas" => Some("SAS"),
        "sass" => Some("Sass"),
        "scala" => Some("Scala"),
        "scheme" => Some("Scheme"),
        "scss" => Some("SCSS"),
        "sdbl" => Some("1C (Query)"),
        "shaderlab" => Some("ShaderLab"),
        "shellscript" => Some("Shell"),
        "shellsession" => Some("Shell Session"),
        "smalltalk" => Some("Smalltalk"),
        "solidity" => Some("Solidity"),
        "soy" => Some("Closure Templates"),
        "sparql" => Some("SPARQL"),
        "splunk" => Some("Splunk Query Language"),
        "sql" => Some("SQL"),
        "ssh-config" => Some("SSH Config"),
        "stata" => Some("Stata"),
        "stylus" => Some("Stylus"),
        "surrealql" => Some("SurrealQL"),
        "svelte" => Some("Svelte"),
        "swift" => Some("Swift"),
        "system-verilog" => Some("SystemVerilog"),
        "systemd" => Some("systemd Units"),
        "talonscript" => Some("TalonScript"),
        "tasl" => Some("Tasl"),
        "tcl" => Some("Tcl"),
        "templ" => Some("Templ"),
        "terraform" => Some("Terraform"),
        "tex" => Some("TeX"),
        "toml" => Some("TOML"),
        "ts-tags" => Some("TypeScript with Tags"),
        "tsv" => Some("TSV"),
        "tsx" => Some("TSX"),
        "turtle" => Some("Turtle"),
        "twig" => Some("Twig"),
        "typescript" => Some("TypeScript"),
        "typespec" => Some("TypeSpec"),
        "typst" => Some("Typst"),
        "v" => Some("V"),
        "vala" => Some("Vala"),
        "vb" => Some("Visual Basic"),
        "verilog" => Some("Verilog"),
        "vhdl" => Some("VHDL"),
        "viml" => Some("Vim Script"),
        "vue" => Some("Vue"),
        "vue-directives" => Some("Vue Directives"),
        "vue-html" => Some("Vue HTML"),
        "vue-interpolations" => Some("Vue Interpolations"),
        "vue-sfc-style-variable-injection" => Some("Vue SFC Style Variables"),
        "vue-vine" => Some("Vue Vine"),
        "vyper" => Some("Vyper"),
        "wasm" => Some("WebAssembly"),
        "wenyan" => Some("Wenyan"),
        "wgsl" => Some("WGSL"),
        "wikitext" => Some("Wikitext"),
        "wit" => Some("WebAssembly Interface Types"),
        "wolfram" => Some("Wolfram"),
        "xml" => Some("XML"),
        "xsl" => Some("XSL"),
        "yaml" => Some("YAML"),
        "zenscript" => Some("ZenScript"),
        "zig" => Some("Zig"),
        _ => None,
    }
}

fn describe(d: &Detected, encoding: Encoding, mode: Mode, size: &str, error: Option<&str>) -> String {
    let what = match (d.kind, d.image) {
        (_, Some(format)) => format!("{format} image"),
        (Kind::Binary, None) if mode != Mode::Text || encoding == d.encoding => "Binary".to_owned(),
        _ => encoding.label().to_owned(),
    };
    let mode = match mode {
        Mode::Text => "Text",
        Mode::Hex => "Hex",
        Mode::Image => "Image",
        Mode::Table => "Table",
    };
    let mut s = format!("{mode}  ·  {what}  ·  {size}");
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

/// The separator in a name from search results (`src\deep\x`), for
/// shortening it from the start: the system's, or `/` (other plugins).
fn name_sep(name: &str) -> &'static str {
    if name.contains(std::path::MAIN_SEPARATOR) { std::path::MAIN_SEPARATOR_STR } else { "/" }
}

/// A message in the middle of the view; for screen readers, a label that
/// can have the keyboard focus. Returns its id.
fn note(ui: &Ui, p: &egui::Painter, body: Rect, theme: &Theme, title: &str, text: &str, uid: u64) -> egui::Id {
    let c = pos2(body.center().x, body.top() + (body.height() * 0.35).min(160.0));
    let room = (body.width() - 32.0).max(20.0);
    let id = egui::Id::unique(("xcmd-viewer-note", uid));
    let response = ui.interact(body, id, Sense::click());
    // The title (a name): on one line, cut short (…) if need be, and then
    // in full on hover.
    if !title.is_empty() {
        let (g, cut) = crate::panel::elide_name(ui, title, FontId::proportional(15.0), theme.text, false, room, name_sep(title));
        let at = c - vec2(g.size().x / 2.0, 12.0 + g.size().y / 2.0);
        let shown = Rect::from_min_size(at, g.size());
        p.galley(at, g, theme.text);
        if cut && response.hover_pos().is_some_and(|q| shown.contains(q)) {
            // (At the pointer: the response is the whole view's.)
            response.on_hover_text_at_pointer(title);
        }
    }
    // The text: wrapped, each line centered.
    let mut job = egui::text::LayoutJob::simple(text.to_owned(), FontId::proportional(13.0), theme.faint, room);
    job.halign = egui::Align::Center;
    let g = ui.fonts_mut(|f| f.layout_job(job));
    let first = ui.fonts_mut(|f| f.row_height(&FontId::proportional(13.0)));
    p.galley(pos2(c.x, c.y + 12.0 - first / 2.0), g, theme.faint);
    ui.ctx().accesskit_node_builder(id, |b| {
        b.set_role(egui::accesskit::Role::Label);
        b.set_label(if title.is_empty() { text.to_owned() } else { format!("{title}. {text}") });
        b.set_bounds(ak(body));
    });
    id
}

/// A message screen readers read out when it changes (politely: after what
/// they are saying).
fn announce(ctx: &egui::Context, id: egui::Id, text: &str) {
    ctx.accesskit_node_builder(id, |b| {
        b.set_role(egui::accesskit::Role::Status);
        b.set_live(egui::accesskit::Live::Polite);
        b.set_label(text);
    });
}

/// Whether a screen reader (AccessKit) is listening this frame.
fn a11y_on(ctx: &egui::Context) -> bool {
    ctx.accesskit_node_builder(egui::Id::unique("xcmd-viewer-a11y-probe"), |b| b.set_role(egui::accesskit::Role::GenericContainer)).is_some()
}

/// An egui rect for AccessKit.
pub(crate) fn ak(r: Rect) -> egui::accesskit::Rect {
    egui::accesskit::Rect { x0: r.min.x.into(), y0: r.min.y.into(), x1: r.max.x.into(), y1: r.max.y.into() }
}

/// Widgets made in `f` are, for screen readers, inside the node `parent`.
fn a11y_inside(ui: &mut Ui, parent: egui::Id, f: impl FnOnce(&mut Ui)) {
    ui.scope_builder(egui::UiBuilder::new().accessibility_parent(parent), f);
}

/// What a button is to a screen reader.
#[derive(Clone, Copy)]
pub(crate) enum Ak {
    Button,
    /// On or off (Wrap, Match case).
    Toggle(bool),
    /// One of several (Text / Hex / Image).
    Radio(bool),
}

/// A button for screen readers: its name, what it is, whether it is on.
fn ak_button(ctx: &egui::Context, id: egui::Id, r: Rect, label: &str, kind: Ak, enabled: bool) {
    use egui::accesskit::{Action, Role, Toggled};
    ctx.accesskit_node_builder(id, |b| {
        let (role, on) = match kind {
            Ak::Button => (Role::Button, None),
            Ak::Toggle(t) => (Role::Switch, Some(t)),
            Ak::Radio(t) => (Role::RadioButton, Some(t)),
        };
        b.set_role(role);
        if let Some(t) = on {
            set_toggled(b, if t { Toggled::True } else { Toggled::False });
        }
        b.set_label(label);
        b.set_bounds(ak(r));
        if enabled {
            b.add_action(Action::Click);
        } else {
            b.set_disabled();
        }
    });
}

fn set_toggled(b: &mut egui::accesskit::Node, t: egui::accesskit::Toggled) {
    b.set_toggled(t);
}

/// A button that is on (a mode, Wrap, Match case, an open menu): filled as
/// a selection and outlined, so it can be told from one that is off.
/// Room for the search's status ("3 of 17", "No matches") after ↑ ↓.
const FIND_STATUS_W: f32 = 150.0;

fn draw_on(p: &egui::Painter, r: Rect, theme: &Theme) {
    p.rect(r, 5.0, theme.selection, Stroke::new(1.0_f32, theme.accent), egui::StrokeKind::Inside);
}

/// A scrollbar's thumb when the mouse isn't on it: 3:1 against the view.
fn thumb_color(theme: &Theme) -> Color32 {
    if theme.high_contrast.is_some() {
        theme.text
    } else if theme.dark {
        Color32::from_rgb(0x68, 0x6d, 0x77)
    } else {
        Color32::from_rgb(0x8a, 0x90, 0x9b)
    }
}

/// The selection while the viewer hasn't the keys: gray, and as plain to
/// see as the blue one.
fn inactive_selection(theme: &Theme) -> Color32 {
    if theme.high_contrast.is_some() {
        theme.selection_inactive
    } else if theme.dark {
        Color32::from_rgba_unmultiplied(0xff, 0xff, 0xff, 0x1e)
    } else {
        Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x1c)
    }
}

/// The most characters in a text run (AccessKit counts them in a byte).
const RUN_MAX: usize = 255;

/// The characters of `text` (at most `RUN_MAX`) for a text run: their
/// lengths in bytes, and where its words start (in characters).
fn run_lengths(text: &str) -> (Vec<u8>, Vec<u8>) {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let (mut chars, mut starts) = (Vec::new(), vec![0u8]);
    let mut after_word_end = false;
    for c in text.chars() {
        if word(c) && after_word_end && !chars.is_empty() {
            starts.push(chars.len() as u8);
        }
        after_word_end = !word(c);
        chars.push(c.len_utf8() as u8);
    }
    (chars, starts)
}

/// A line of text for screen readers: `text` at `r`, the characters
/// `char_w` apart from `x0` (one position each, given as `xs` when they
/// aren't evenly spaced).
fn ak_run(ctx: &egui::Context, id: egui::Id, r: Rect, text: &str, xs: Option<Vec<f32>>, char_w: f32) {
    use egui::accesskit::{Role, TextDirection};
    let (lengths, words) = run_lengths(text);
    let n = lengths.len();
    let xs = xs.unwrap_or_else(|| (0..n).map(|i| i as f32 * char_w).collect());
    ctx.accesskit_node_builder(id, |b| {
        b.set_role(Role::TextRun);
        b.set_bounds(ak(r));
        b.set_text_direction(TextDirection::LeftToRight);
        b.set_value(text);
        b.set_character_lengths(lengths);
        b.set_character_positions(xs);
        b.set_character_widths(vec![char_w; n]);
        b.set_word_starts(words);
    });
}

/// Matches of the search text, marked on screen (the current one is the selection).
///
/// Amber, as find highlights usually are, so they stand apart from the
/// (blue) selection; translucent on dark, so the text stays readable.
///
/// Under High Contrast: the link color, drawn as a line under the text
/// (`Theme::text_band`), as the selection is in the highlight.
fn mark_color(theme: &Theme) -> Color32 {
    if theme.high_contrast.is_some() {
        theme.accent
    } else if theme.dark {
        Color32::from_rgba_unmultiplied(0xff, 0xb8, 0x00, 0x48)
    } else {
        Color32::from_rgb(0xff, 0xe5, 0x8f)
    }
}

/// The outline round the current match.
fn match_stroke(theme: &Theme) -> Stroke {
    Stroke::new(1.5_f32, theme.accent)
}

/// ⌃ or ⌄.
pub(crate) fn chevron(p: &egui::Painter, c: egui::Pos2, up: bool, color: Color32) {
    let stroke = Stroke::new(1.4_f32, color);
    let d = if up { -2.5 } else { 2.5 };
    p.line_segment([c + vec2(-4.5, -d), c + vec2(0.0, d)], stroke);
    p.line_segment([c + vec2(0.0, d), c + vec2(4.5, -d)], stroke);
}

/// A close button's ✕ (also the terminal's).
pub(crate) fn cross(p: &egui::Painter, c: egui::Pos2, color: Color32) {
    let d = 4.0;
    let stroke = Stroke::new(1.3_f32, color);
    p.line_segment([c + vec2(-d, -d), c + vec2(d, d)], stroke);
    p.line_segment([c + vec2(-d, d), c + vec2(d, -d)], stroke);
}

/// A window with an arrow out of its corner (also the terminal's).
pub(crate) fn pop_out_icon(p: &egui::Painter, c: egui::Pos2, color: Color32) {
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
    comparison: Option<compare::Comparison>,
}

/// A comparison window's title: the file's name, or both if they differ.
fn compare_title(left: &Target, right: &Target) -> String {
    let name = |t: &Target| match t {
        Target::File { name, .. } | Target::RemoteFile { name, .. } => name.clone(),
        _ => String::new(),
    };
    let (a, b) = (name(left), name(right));
    match (a.is_empty(), b.is_empty()) {
        (false, false) if a != b => format!("{a} ↔ {b} — Cross Commander"),
        (false, _) => format!("{a} (compared) — Cross Commander"),
        (true, false) => format!("{b} (compared) — Cross Commander"),
        (true, true) => "Compare files — Cross Commander".to_owned(),
    }
}

/// Two files compared in the panels (Shift+F3 in compare mode): the left
/// one where the left list was, the right one where the right list was.
pub struct PanelComparison {
    viewer: Viewer,
    comparison: compare::Comparison,
}

impl PanelComparison {
    pub fn new(ctx: &egui::Context, targets: [Target; 2], opts: xcmd_core::view::diff::Options) -> Self {
        let [left, right] = targets;
        let mut viewer = Viewer::new(ctx);
        viewer.follow(left);
        let mut comparison = compare::Comparison::new(ctx, right);
        comparison.set_in_window(false);
        comparison.set_options(opts);
        PanelComparison { viewer, comparison }
    }

    /// What the comparison ignores, if changed in its bar since last asked.
    pub fn take_options(&mut self) -> Option<xcmd_core::view::diff::Options> {
        self.comparison.take_changed_options()
    }

    /// A key or event for it (see `Viewer::input`).
    pub fn input(&mut self, e: &egui::Event) -> Option<Option<Action>> {
        self.comparison.input(&mut self.viewer, e)
    }

    /// Draws it across `ui`'s available space, split at `gap` (the panels'
    /// splitter: its left and right edge).
    pub fn show(&mut self, ui: &mut Ui, theme: &Theme, gap: (f32, f32)) -> Vec<Action> {
        self.comparison.show_in_panels(&mut self.viewer, ui, theme, gap)
    }

    /// Both files in one column: there is no splitter between sides.
    pub fn is_inline(&self) -> bool {
        self.comparison.is_inline()
    }

    /// Swaps the sides (with the panels, see `SwapPanels`).
    pub fn swap(&mut self) {
        self.comparison.swap(&mut self.viewer);
    }

    /// The files compared: left, right.
    #[cfg(test)]
    pub fn targets(&self) -> [&Target; 2] {
        [self.viewer.target(), self.comparison.right.target()]
    }
}

impl ViewerWindow {
    /// A viewer that was elsewhere (the quick view, below a table's
    /// rows), in a window of its own as it was: its mode, encoding, scroll,
    /// selection and search stay.
    pub fn of(ctx: &egui::Context, n: u64, viewer: Viewer) -> Self {
        let win = DialogWindow::new(ctx, n, Self::title(viewer.target())).resizable(vec2(920.0, 660.0), vec2(420.0, 240.0)).standalone();
        ViewerWindow { win, viewer, comparison: None }
    }

    fn title(target: &Target) -> String {
        match target {
            Target::File { name, .. } | Target::RemoteFile { name, .. } | Target::Note { title: name, .. } => format!("{name} — Cross Commander"),
            Target::Nothing => "Cross Commander".to_owned(),
        }
    }

    pub fn comparing(ctx: &egui::Context, n: u64, targets: [Target; 2], opts: xcmd_core::view::diff::Options) -> Self {
        let [left, right] = targets;
        let win = DialogWindow::new(ctx, n, compare_title(&left, &right))
            .resizable(vec2(1200.0, 720.0), vec2(640.0, 300.0)).standalone();
        let mut viewer = Viewer::new(ctx);
        viewer.follow(left);
        let mut comparison = compare::Comparison::new(ctx, right);
        comparison.set_options(opts);
        Self { win, viewer, comparison: Some(comparison) }
    }

    /// Comparing files: what the comparison ignores, if changed in its bar
    /// since last asked.
    pub fn take_compare_options(&mut self) -> Option<xcmd_core::view::diff::Options> {
        self.comparison.as_mut().and_then(|c| c.take_changed_options())
    }

    /// The comparison that was in the panels, in a window of its own now.
    pub fn from_panels(ctx: &egui::Context, n: u64, compared: PanelComparison) -> Self {
        let win = DialogWindow::new(ctx, n, compare_title(compared.viewer.target(), compared.comparison.right.target()))
            .resizable(vec2(1200.0, 720.0), vec2(640.0, 300.0)).standalone();
        let PanelComparison { viewer, mut comparison } = compared;
        comparison.set_in_window(true);
        Self { win, viewer, comparison: Some(comparison) }
    }

    /// Comparing files: what is compared on the right (the left is `viewer`).
    #[cfg(test)]
    pub fn compared_target(&self) -> Option<&Target> {
        self.comparison.as_ref().map(|c| c.right.target())
    }

    /// Shows the window for this frame; false when it is to close.
    pub fn show(&mut self, ctx: &egui::Context, env: &WindowEnv<'_>) -> bool {
        let viewer = &mut self.viewer;
        let comparison = &mut self.comparison;
        let theme = env.theme;
        let shown = self.win.show(ctx, env, |ui, own_window| {
            let mut close = false;
            // Its own window has its own keyboard. Drawn inside the main
            // window, it shares the main window's (see `XcmdApp::handle_keys`).
            if own_window {
                let mut actions = Vec::new();
                ui.input_mut(|i| {
                    i.events.retain(|e| match match comparison {
                        Some(compare) => compare.input(viewer, e),
                        None => viewer.input(e, true),
                    } {
                        Some(a) => {
                            actions.extend(a);
                            false
                        }
                        None => true,
                    })
                });
                close |= actions.contains(&Action::Close);
            }
            close |= match comparison {
                Some(compare) => compare.show(viewer, ui, theme),
                None => viewer.show(ui, Look { theme, focused: true, in_window: true, attached: None, joined: false }).contains(&Action::Close),
            };
            close
        });
        // Its sides may have been swapped (Ctrl+U): the title follows.
        if let Some(compare) = &self.comparison {
            let title = compare_title(self.viewer.target(), compare.right.target());
            if self.win.title != title {
                self.win.title = title;
            }
        }
        !(shown.close_requested || shown.inner.unwrap_or(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeId;

    #[test]
    fn a_compressed_stream_shows_what_it_holds_and_hex_its_bytes() {
        use std::io::Write;
        fn frame(viewer: &mut Viewer, ctx: &egui::Context) {
            ctx.run_ui(
                egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 500.0))), ..Default::default() },
                |ui| {
                    viewer.show(ui, Look { theme: &Theme::light(), focused: true, in_window: true, attached: None, joined: false });
                },
            ).drop_without_applying_deltas();
        }
        fn wait(viewer: &mut Viewer, ctx: &egui::Context, what: &str, done: impl Fn(&Viewer) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !done(viewer) {
                frame(viewer, ctx);
                assert!(Instant::now() < deadline, "no {what}: mode {:?}, note {:?}", viewer.mode, viewer.packed_note());
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // The archive plugins say what they open (in the background).
        let deadline = Instant::now() + Duration::from_secs(20);
        while crate::containers::inspected().is_none() {
            assert!(Instant::now() < deadline, "the archive plugins didn't answer");
            std::thread::sleep(Duration::from_millis(20));
        }
        let dir = tempfile::tempdir().unwrap();
        // Named as if it weren't compressed: it's the bytes that tell.
        let path = dir.path().join("notes.log");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&b"first line\nsecond line\n".repeat(50)).unwrap();
        std::fs::write(&path, gz.finish().unwrap()).unwrap();
        let ctx = egui::Context::default();
        let mut viewer = Viewer::new(&ctx);
        viewer.follow(Target::File { path: path.to_string_lossy().into_owned(), name: "notes.log".into(), place: None });
        let open_text = |v: &Viewer| {
            v.next.is_none()
                && v.mode == Mode::Text
                && v.shown.as_ref().is_some_and(|s| matches!(&*s.state(), FileState::Open { doc, .. } if doc.len() == 1150))
        };
        wait(&mut viewer, &ctx, "the text it holds", open_text);
        let note = viewer.packed_note().unwrap();
        assert!(note.starts_with("Gzip stream  ·  ") && note.ends_with(" → 1.1 KB"), "{note}");
        // Hex: the compressed bytes, as stored.
        viewer.key(Key::H, Modifiers::NONE, true);
        wait(&mut viewer, &ctx, "the compressed bytes", |v| {
            v.next.is_none() && v.mode == Mode::Hex && v.shown.as_ref().is_some_and(|s| s.path == path)
        });
        viewer.key(Key::T, Modifiers::NONE, true);
        wait(&mut viewer, &ctx, "the text again", open_text);
        // Another file: the decompressed one goes.
        let unpacked = viewer.packed.as_ref().and_then(|p| p.unpacked.as_ref()).unwrap().path.clone();
        assert!(unpacked.exists());
        viewer.follow(Target::Nothing);
        assert!(viewer.packed.is_none());
    }

    #[test]
    fn an_archive_shows_what_it_holds_and_enter_asks_to_open_it() {
        fn frame(viewer: &mut Viewer, ctx: &egui::Context) {
            ctx.run_ui(
                egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 500.0))), ..Default::default() },
                |ui| {
                    viewer.show(ui, Look { theme: &Theme::light(), focused: true, in_window: true, attached: None, joined: false });
                },
            ).drop_without_applying_deltas();
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while crate::containers::inspected().is_none() {
            assert!(Instant::now() < deadline, "the archive plugins didn't answer");
            std::thread::sleep(Duration::from_millis(20));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup.bin");
        let mut tar = tar::Builder::new(Vec::new());
        for (name, data) in [("notes.txt", &b"hello"[..]), ("docs/readme.txt", &b"read me"[..])] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, name, data).unwrap();
        }
        std::fs::write(&path, tar.into_inner().unwrap()).unwrap();
        let ctx = egui::Context::default();
        let mut viewer = Viewer::new(&ctx);
        let target = Target::File { path: path.to_string_lossy().into_owned(), name: "backup.bin".into(), place: None };
        viewer.follow(target.clone());
        let deadline = Instant::now() + Duration::from_secs(20);
        while !(viewer.next.is_none() && viewer.mode == Mode::Text && viewer.packed.as_ref().is_some_and(|p| !p.original)) {
            frame(&mut viewer, &ctx);
            assert!(Instant::now() < deadline, "no listing: mode {:?}, note {:?}", viewer.mode, viewer.packed_note());
            std::thread::sleep(Duration::from_millis(5));
        }
        let listed = viewer.packed.as_ref().and_then(|p| p.unpacked.as_ref()).unwrap();
        assert_eq!(std::fs::read_to_string(&listed.path).unwrap(), "docs/\nnotes.txt\ndocs/readme.txt\n", "folders first, then what they hold");
        let note = viewer.packed_note().unwrap();
        assert!(note.ends_with("  ·  2 files, 1 folder  ·  Enter opens it as a folder"), "{note}");
        // Enter: the app is asked to open it as a folder.
        assert_eq!(viewer.take_archive_request(), None);
        viewer.key(Key::Enter, Modifiers::NONE, true);
        assert_eq!(viewer.take_archive_request(), Some(target));
        assert_eq!(viewer.take_archive_request(), None, "once");
    }

    #[test]
    fn language_override_is_only_for_the_current_file() {
        fn frame(viewer: &mut Viewer, ctx: &egui::Context) {
            ctx.run_ui(
                egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 500.0))), ..Default::default() },
                |ui| {
                    viewer.show(ui, Look { theme: &Theme::light(), focused: true, in_window: true, attached: None, joined: false });
                },
            ).drop_without_applying_deltas();
        }
        fn wait_for(viewer: &mut Viewer, ctx: &egui::Context, language: &str) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                frame(viewer, ctx);
                if viewer.next.is_none() && viewer.syntax.language() == Some(language) {
                    break;
                }
                assert!(Instant::now() < deadline, "expected {language}, got {:?}", viewer.syntax.language());
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let (a, b) = (a.join("script"), b.join("script"));
        std::fs::write(&a, "<?xml version=\"1.0\"?>\n<root/>\n").unwrap();
        std::fs::write(&b, "#!/usr/bin/env swift\nprint(1)\n").unwrap();
        let target = |path: &std::path::Path| Target::File {
            path: path.to_string_lossy().into_owned(),
            name: "script".to_owned(),
            place: None,
        };
        let ctx = egui::Context::default();
        let mut viewer = Viewer::new(&ctx);
        viewer.follow(target(&a));
        wait_for(&mut viewer, &ctx, "xml");

        let index = viewer_languages().iter().position(|language| language == "rust").unwrap() + 2;
        viewer.choose_language(index);
        wait_for(&mut viewer, &ctx, "rust");
        viewer.follow(target(&a));
        assert_eq!(viewer.language.as_deref(), Some("rust"));
        viewer.reopen();
        wait_for(&mut viewer, &ctx, "rust");

        viewer.follow(target(&b));
        viewer.choose_language(1);
        wait_for(&mut viewer, &ctx, "swift");
        assert!(viewer.language.is_none());
        viewer.follow(target(&a));
        wait_for(&mut viewer, &ctx, "xml");
    }

    #[test]
    fn language_names_cover_the_registry_and_search_uses_names_and_ids() {
        let languages = viewer_languages();
        let missing: Vec<_> = languages.iter().filter(|language| known_language_label(language).is_none()).collect();
        assert!(missing.is_empty(), "languages without display names: {missing:?}");
        assert!(languages.windows(2).all(|pair| language_label(&pair[0]).to_lowercase() <= language_label(&pair[1]).to_lowercase()));
        for (id, name, queries) in [
            ("csharp", "C#", &["C#", "csharp"][..]),
            ("cpp", "C++", &["C++", "cpp"][..]),
            ("fsharp", "F#", &["F#", "fsharp"][..]),
            ("objective-cpp", "Objective-C++", &["Objective-C++", "objective-cpp"][..]),
            ("shellscript", "Shell", &["Shell", "shellscript"][..]),
            ("powershell", "PowerShell", &["PowerShell"][..]),
        ] {
            assert_eq!(language_label(id), name);
            let index = languages.iter().position(|language| language == id).unwrap() + 2;
            for query in queries {
                assert!(language_matches(query).contains(&index), "{query} must find {name}");
            }
        }
    }

    #[test]
    fn svg_raster_size_respects_zoom_and_texture_limit() {
        assert_eq!(svg_raster_side(200, 100, 2.5, 4096), 500);
        assert_eq!(svg_raster_side(200, 100, 32.0, 1024), 1024);
        assert_eq!(svg_raster_side(2000, 1000, 32.0, 32768), 16384);
        assert_eq!(svg_raster_side(1, 1, 0.01, 4096), 1);
    }

    #[test]
    fn remote_image_is_read_and_decoded() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
        command.env("XCMD_TEST_PLUGIN", "remote");
        let host = Arc::new(PluginHost::spawn(command, Arc::new(|| {})).unwrap());
        let ctx = egui::Context::default();
        let theme = Theme::current(&ctx, &ThemeId::Midnight.palette(), &ThemeId::Daylight.palette());
        let mut viewer = Viewer::new(&ctx);
        viewer.follow(Target::RemoteFile { path: "/bucket/picture.png".into(), name: "picture.png".into(), host: RemoteHost(host) });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                viewer.show(ui, Look { theme: &theme, focused: true, in_window: true, attached: None, joined: false });
            });
            output.drop_without_applying_deltas();
            match &viewer.picture {
                Some(Picture::Ready(p)) => {
                    assert_eq!((p.width, p.height), (1, 1));
                    assert!(viewer.pictures.is_empty(), "remote images are not cached by local path");
                    break;
                }
                Some(Picture::Failed(error)) => panic!("remote image failed: {error}"),
                _ => {}
            }
            assert!(Instant::now() < deadline, "remote image did not load");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn remote_svg_opens_as_image_and_can_be_shown_as_text() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
        command.env("XCMD_TEST_PLUGIN", "remote");
        let host = Arc::new(PluginHost::spawn(command, Arc::new(|| {})).unwrap());
        let ctx = egui::Context::default();
        let theme = Theme::current(&ctx, &ThemeId::Midnight.palette(), &ThemeId::Daylight.palette());
        let mut viewer = Viewer::new(&ctx);
        viewer.follow(Target::RemoteFile { path: "/bucket/picture.svg".into(), name: "picture.svg".into(), host: RemoteHost(host) });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                viewer.show(ui, Look { theme: &theme, focused: true, in_window: true, attached: None, joined: false });
            });
            output.drop_without_applying_deltas();
            match &viewer.picture {
                Some(Picture::Ready(p)) => {
                    assert_eq!((p.width, p.height), (2, 1));
                    assert_eq!(viewer.mode, Mode::Image);
                    break;
                }
                Some(Picture::Failed(error)) => panic!("remote SVG failed: {error}"),
                _ => {}
            }
            assert!(Instant::now() < deadline, "remote SVG did not load");
            std::thread::sleep(Duration::from_millis(5));
        }
        viewer.zoom = Some(4.0);
        loop {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                viewer.show(ui, Look { theme: &theme, focused: true, in_window: true, attached: None, joined: false });
            });
            output.drop_without_applying_deltas();
            match &viewer.picture {
                Some(Picture::Ready(p)) if p.raster_side == 8 => break,
                Some(Picture::Failed(error)) => panic!("remote SVG failed: {error}"),
                _ => {}
            }
            assert!(Instant::now() < deadline, "zoomed SVG did not render at 8 pixels");
            std::thread::sleep(Duration::from_millis(5));
        }
        viewer.zoom = Some(2.0);
        loop {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                viewer.show(ui, Look { theme: &theme, focused: true, in_window: true, attached: None, joined: false });
            });
            output.drop_without_applying_deltas();
            if matches!(&viewer.picture, Some(Picture::Ready(p)) if p.raster_side == 4) {
                break;
            }
            assert!(Instant::now() < deadline, "zoomed-out SVG did not render at 4 pixels");
            std::thread::sleep(Duration::from_millis(5));
        }
        viewer.set_mode(Mode::Text, viewer.shown_kind());
        assert_eq!(viewer.mode, Mode::Text);
    }

    #[test]
    fn format_and_search_shortcuts_do_not_interfere_with_search_text() {
        let ctx = egui::Context::default();
        let mut viewer = Viewer::new(&ctx);
        viewer.mode = Mode::Text;
        viewer.format_kind = Some(FormatKind::Html);
        let key = |key, modifiers| egui::Event::Key {
            key, physical_key: None, pressed: true, repeat: false, modifiers,
        };
        assert_eq!(viewer.input(&key(Key::F, Modifiers::NONE), true), Some(None));
        assert!(viewer.format);
        viewer.input(&egui::Event::Text("f".into()), true);
        assert!(viewer.format);
        viewer.input(&key(Key::F, Modifiers::NONE), true);
        assert!(!viewer.format);
        viewer.input(&key(Key::Slash, Modifiers::NONE), true);
        viewer.input(&egui::Event::Text("/".into()), true);
        assert!(viewer.find.as_ref().is_some_and(|f| f.typing && f.edit.text().is_empty()));
        viewer.input(&key(Key::F, Modifiers::NONE), true);
        viewer.input(&egui::Event::Text("f".into()), true);
        viewer.input(&key(Key::Slash, Modifiers::NONE), true);
        viewer.input(&egui::Event::Text("/".into()), true);
        assert_eq!(viewer.find.as_ref().unwrap().edit.text(), "f/");
        assert!(!viewer.format);
        viewer.close_find();
        viewer.mode = Mode::Hex;
        viewer.input(&key(Key::F, Modifiers::NONE), true);
        assert!(!viewer.format);
        viewer.input(&key(Key::F, Modifiers { ctrl: true, command: true, ..Modifiers::NONE }), true);
        assert!(viewer.find.as_ref().is_some_and(|f| f.typing));
    }

    #[test]
    fn format_button_prettifies_only_the_view_and_combines_with_wrap() {
        fn frame(viewer: &mut Viewer, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
            ctx.run_ui(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 500.0))),
                events, ..Default::default()
            }, |ui| { viewer.show(ui, Look { theme: &Theme::light(), focused: true, in_window: true, attached: None, joined: false }); })
        }
        fn click(viewer: &mut Viewer, ctx: &egui::Context, button: &str) {
            frame(viewer, ctx, vec![]).drop_without_applying_deltas();
            let id = egui::Id::unique(("xcmd-viewer-header", viewer.uid)).with(button);
            let pos = ctx.read_response(id).expect("header button").rect.center();
            for pressed in [true, false] {
                frame(viewer, ctx, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
                }]).drop_without_applying_deltas();
            }
        }
        fn body_text(output: &egui::FullOutput) -> Vec<String> {
            output.shapes.iter().filter_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.pos.y > HEADER_H && t.pos.y < 500.0 - FOOTER_H => Some(t.galley.text().to_owned()),
                _ => None,
            }).collect()
        }
        let dir = tempfile::tempdir().unwrap();
        for (name, source, expected, kind) in [
            ("data.json", "{\"a\":[1,2],\"b\":{}}\n", "  \"a\": [", Some(FormatKind::Json)),
            ("data.xml", "<root><child a=\"x > y\">value</child></root>\n", "  <child a=\"x > y\">value</child>", Some(FormatKind::Xml)),
            ("data.html", "<html><body><div>value</div></body></html>\n", "    <div>value</div>", Some(FormatKind::Html)),
            ("data.css", "a:hover{color:red;margin:0}\n", "  color:red;", Some(FormatKind::Css)),
            ("data.js", "function f(){return 1;}\n", "  return 1;", Some(FormatKind::Script)),
            ("data.ts", "function f():number{return 1;}\n", "  return 1;", Some(FormatKind::Script)),
            ("data.jsx", "function F(){return <b>Hi</b>;}\n", "  return <b>Hi</b>;", Some(FormatKind::Jsx)),
            ("data.tsx", "function F():Element{return <b>Hi</b>;}\n", "  return <b>Hi</b>;", Some(FormatKind::Jsx)),
            ("no-extension", "<?xml version=\"1.0\"?>\n<root><child/></root>\n", "  <child/>", Some(FormatKind::Xml)),
            ("json-no-extension", "[1,2]\n", "  1,", Some(FormatKind::Json)),
            ("plain.txt", "some plain text\n", "", None),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, source).unwrap();
            let ctx = egui::Context::default();
            let mut viewer = Viewer::new(&ctx);
            viewer.follow(Target::File { path: path.to_string_lossy().into_owned(), name: name.into(), place: None });
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let output = frame(&mut viewer, &ctx, vec![]);
                let ready = body_text(&output).iter().any(|s| s.contains(source.lines().last().unwrap()));
                output.drop_without_applying_deltas();
                if ready && viewer.format_source.is_some() { break; }
                assert!(Instant::now() < deadline, "file did not open: {name}");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(viewer.format_kind, kind, "{name}");
            click(&mut viewer, &ctx, "format");
            if kind.is_none() { assert!(!viewer.format); continue; }
            assert!(viewer.format && !viewer.wrap);
            let output = frame(&mut viewer, &ctx, vec![]);
            assert!(body_text(&output).contains(&expected.to_owned()), "{name}: {:?}", body_text(&output));
            output.drop_without_applying_deltas();
            click(&mut viewer, &ctx, "wrap");
            assert!(viewer.wrap && viewer.format);
            let output = frame(&mut viewer, &ctx, vec![]);
            assert!(body_text(&output).contains(&expected.to_owned()));
            output.drop_without_applying_deltas();
            viewer.ops.push(Op::SelectAll);
            frame(&mut viewer, &ctx, vec![]).drop_without_applying_deltas();
            viewer.ops.push(Op::Copy);
            loop {
                let output = frame(&mut viewer, &ctx, vec![]);
                let copied = output.platform_output.commands.iter().any(|command| {
                    matches!(command, egui::OutputCommand::CopyText(text) if text == source)
                });
                output.drop_without_applying_deltas();
                if copied { break; }
                assert!(Instant::now() < deadline, "copy did not return the original bytes");
                std::thread::sleep(Duration::from_millis(5));
            }
            let caret = viewer.caret;
            click(&mut viewer, &ctx, "format");
            assert!(!viewer.format && viewer.wrap);
            assert_eq!(viewer.caret, caret, "formatting must not change source offsets");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
            viewer.set_mode(Mode::Hex, viewer.shown_kind());
            click(&mut viewer, &ctx, "format");
            assert!(!viewer.format, "Hex mode must not enable formatting");
        }
    }

    #[test]
    fn code_is_shown_in_color() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.rs");
        std::fs::write(&path, "fn main() {\n    let s = \"hi\";\n}\n").unwrap();
        let ctx = egui::Context::default();
        let theme = Theme::current(&ctx, &ThemeId::Midnight.palette(), &ThemeId::Daylight.palette());
        let mut viewer = Viewer::new(&ctx);
        viewer.follow(Target::File { path: path.to_string_lossy().into_owned(), name: "main.rs".into(), place: None });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                viewer.show(ui, Look { theme: &theme, focused: true, in_window: true, attached: None, joined: false });
            });
            let colors: Vec<Color32> = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.job.text.contains("main") => Some(t.galley.job.sections.iter().map(|s| s.format.color).collect::<Vec<_>>()),
                    _ => None,
                })
                .flatten()
                .collect();
            output.drop_without_applying_deltas();
            if colors.iter().any(|c| *c != theme.text) {
                break;
            }
            assert!(Instant::now() < deadline, "the code was not colored");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn folders_of_paths() {
        assert_eq!(parent_of(r"C:\Users\me\notes.txt"), r"C:\Users\me");
        assert_eq!(parent_of(r"C:\notes.txt"), r"C:\");
        assert_eq!(parent_of("/home/me/a.log"), "/home/me");
        assert_eq!(parent_of("/a.log"), "/");
        assert_eq!(parent_of("bucket/dir/key.png"), "bucket/dir");
        assert_eq!(parent_of("a.zip/inner/x.txt"), "a.zip/inner");
        assert_eq!(parent_of("plain"), "");
    }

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
