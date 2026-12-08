//! Syntax highlighting for the viewer's Text mode, with TextMate grammars
//! (the ones VS Code uses, run by `irosashi`).
//!
//! A TextMate grammar is a state machine run line by line: how a line looks
//! depends on the lines before it (a comment or string can go on for many
//! lines). The viewer can show any part of a huge file, read in blocks, so
//! the work is done on a thread of its own, a chunk at a time, never on the
//! frame:
//!
//! * The rows on screen that have no colors yet are sent to the thread,
//!   with the rows from the nearest known state before them. The state at
//!   the start of every [`EVERY`]th row reached from the file's start is
//!   kept, so going back, or a page on, takes a few rows only.
//! * Far from any known state (a jump into the middle of a big file), the
//!   rows are first colored as if a little before them were the start of
//!   the file ([`BACKTRACK`] rows). That is right but for long comments and
//!   the like, and is replaced when the exact states catch up, up to
//!   [`REACH`] bytes on.
//!
//! Until its colors come, a row is drawn plain.

use std::collections::{BTreeMap, HashMap};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::thread;

use eframe::egui::text::{LayoutJob, TextFormat};
use eframe::egui::{self, Color32, FontId};
use irosashi::{Highlighter, HighlighterBuilder, Session, StateStack, Theme, TokenizeOptions};
use xcmd_core::view::doc::{Doc, Missing};
use xcmd_core::view::encoding::Encoding;
use xcmd_core::view::text::Cell;

/// Rows between kept states.
const EVERY: usize = 64;
/// Bytes of rows sent to the thread at a time.
const CHUNK: usize = 256 * 1024;
/// Exact states are worked out up to this many bytes before the screen.
const REACH: u64 = 4 * 1024 * 1024;
/// Further than this from an exact state, the screen is colored from a
/// guess first (see the module's notes).
const QUICK: u64 = 128 * 1024;
/// Rows before the screen a guess starts at.
const BACKTRACK: usize = 200;
/// Longer lines are not colored (a minified file's line could take long).
const MAX_LINE: usize = 32 * 1024;
/// Rows' colors kept, beyond those on screen.
const KEEP_ROWS: usize = 4096;
/// Text should stand out this much from the background (WCAG AA).
const MIN_CONTRAST: f32 = 4.5;
/// The same in a more-contrast theme.
const MORE_CONTRAST: f32 = 7.0;

/// The grammars and themes, loaded once.
fn highlighter() -> Option<&'static Highlighter> {
    static HL: OnceLock<Option<Highlighter>> = OnceLock::new();
    HL.get_or_init(|| {
        HighlighterBuilder::embedded()
            .grammar("smithy", include_bytes!("grammars/smithy.json").as_slice())
            .expect("register Smithy grammar")
            .build()
            .ok()
    })
    .as_ref()
}

/// The grammar for a file of this name, if there is one.
pub fn language_of_name(name: &str) -> Option<String> {
    let registry = highlighter()?.registry();
    let lang = registry.detect_by_filename(name)?;
    registry.resolve_language(lang).map(str::to_owned)
}

/// The grammar names available in the viewer's language menu.
pub fn languages() -> Vec<String> {
    highlighter().map_or_else(Vec::new, Highlighter::languages)
}

/// The grammar a file's first line asks for (`#!/usr/bin/env node`, `<?xml`).
fn language_of_first_line(line: &str) -> Option<String> {
    let registry = highlighter()?.registry();
    let lang = match registry.detect_by_first_line(line) {
        Some(lang) => lang,
        None if line.trim_start_matches('\u{FEFF}').starts_with("<?xml") => "xml",
        None => return None,
    };
    registry.resolve_language(lang).map(str::to_owned)
}

/// A row's colors: from the byte `at` (from the row's start) on, until
/// the next span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub at: u32,
    /// `None`: the text's own color.
    pub color: Option<Color32>,
    pub italic: bool,
}

/// What the colors are for: when any of it changes, they are worked out
/// anew.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    /// The file shown, and its version (see `loader::Change`).
    pub file: usize,
    pub version: u64,
    pub encoding: Encoding,
    pub name: String,
    /// `None`: detect from the name or first line; `"plaintext"`: no grammar.
    pub language: Option<String>,
    pub dark: bool,
    pub bg: Color32,
    /// A more-contrast theme: colors reach 7:1 on `bg`, not 4.5:1.
    pub more_contrast: bool,
}

struct Job {
    lang: String,
    dark: bool,
    bg: Color32,
    more_contrast: bool,
    encoding: Encoding,
    generation: u64,
    /// The state before the first row (`None`: the file's start).
    state: Option<StateStack>,
    exact: bool,
    /// The rows (start and bytes), and where the row after them starts.
    rows: Vec<(u64, Vec<u8>)>,
    end: u64,
    /// Colors are sent back for the rows from here to there.
    show: (u64, u64),
}

struct Done {
    generation: u64,
    exact: bool,
    /// States before rows (exact ones, every `EVERY` rows and at the end).
    states: Vec<(u64, StateStack)>,
    /// The state after the last row (exact or not).
    end: (u64, StateStack),
    rows: Vec<(u64, Arc<[Span]>)>,
}

/// The highlighting of one viewer.
pub struct Highlight {
    source: Option<Source>,
    lang: Option<String>,
    /// The first line is still to be looked at for the language.
    sniff: bool,
    generation: u64,
    worker: Option<(Sender<Job>, Receiver<Done>)>,
    busy: bool,
    /// Exact states before rows (`None`: the file's start).
    states: BTreeMap<u64, Option<StateStack>>,
    /// The state after the last guessed rows.
    guess: Option<(u64, StateStack)>,
    /// Rows' colors, and whether they are exact.
    rows: HashMap<u64, (Arc<[Span]>, bool)>,
    ctx: egui::Context,
}

impl Highlight {
    pub fn new(ctx: &egui::Context) -> Self {
        Highlight {
            source: None,
            lang: None,
            sniff: false,
            generation: 0,
            worker: None,
            busy: false,
            states: BTreeMap::new(),
            guess: None,
            rows: HashMap::new(),
            ctx: ctx.clone(),
        }
    }

    /// The file shown (and how). `None`: nothing to color.
    pub fn set_source(&mut self, source: Option<Source>) {
        if source == self.source {
            return;
        }
        let file_changed = self.source.as_ref().map(|s| (s.file, &s.name)) != source.as_ref().map(|s| (s.file, &s.name));
        let language_changed = self.source.as_ref().map(|s| &s.language) != source.as_ref().map(|s| &s.language);
        if file_changed || language_changed {
            self.lang = source.as_ref().and_then(|s| match s.language.as_deref() {
                Some("plaintext") => None,
                Some(language) => Some(language.to_owned()),
                None => language_of_name(&s.name),
            });
            self.sniff = source.as_ref().is_some_and(|s| s.language.is_none() && self.lang.is_none());
        }
        self.source = source;
        self.reset();
    }

    /// The grammar currently selected by detection or by hand.
    pub fn language(&self) -> Option<&str> {
        self.lang.as_deref()
    }

    /// Whether the first line is still being checked for a language hint.
    pub fn detecting_language(&self) -> bool {
        self.sniff
    }

    fn reset(&mut self) {
        self.generation += 1;
        // A result on its way is of no use any more.
        self.busy = false;
        self.states.clear();
        self.states.insert(0, None);
        self.guess = None;
        self.rows.clear();
    }

    /// The colors of the row starting at `row`, once worked out.
    pub fn row(&self, row: u64) -> Option<Arc<[Span]>> {
        self.rows.get(&row).map(|(s, _)| s.clone())
    }

    /// Takes what the thread did, and sends it the next piece of work for
    /// the rows on screen (`shown`: their starts, in order). Blocks still
    /// to be read for it go into `want`.
    pub fn prepare(&mut self, doc: &mut Doc, shown: &[u64], want: &mut Vec<u64>) {
        self.receive();
        let Some(source) = &self.source else { return };
        if self.sniff {
            match doc.next_row(0).and_then(|end| doc.bytes(0, end.unwrap_or(doc.len()).min(1024))) {
                Ok(bytes) => {
                    self.sniff = false;
                    self.lang = language_of_first_line(&source.encoding.decode_line(&bytes));
                }
                Err(Missing(b)) => want.push(b),
            }
        }
        let Some(lang) = self.lang.clone() else { return };
        if self.busy || shown.is_empty() {
            return;
        }
        if self.rows.len() > KEEP_ROWS + shown.len() {
            self.rows.retain(|r, _| shown.contains(r));
        }
        let missing = shown.iter().position(|r| !self.rows.contains_key(r));
        let guessed = shown.iter().position(|r| self.rows.get(r).is_some_and(|(_, exact)| !exact));
        let last = *shown.last().unwrap_or(&0);
        let Some(first) = missing.or(guessed).map(|i| shown[i]) else { return };
        let (&from, state) = self.states.range(..=first).next_back().expect("the file's start is always known");
        let gap = first - from;
        let (start, state, exact) = if missing.is_some() && gap > QUICK {
            // Far from the known states: a guess first.
            match &self.guess {
                Some((at, st)) if *at <= first && first - *at <= CHUNK as u64 => (*at, Some(st.clone()), false),
                _ => (back(doc, first), None, false),
            }
        } else if gap <= REACH {
            (from, state.clone(), true)
        } else {
            return;
        };
        let mut rows = Vec::new();
        let mut bytes = 0;
        let mut row = start;
        let end = loop {
            let next = match doc.next_row(row) {
                Ok(n) => n,
                Err(Missing(b)) => {
                    want.push(b);
                    break None;
                }
            };
            let stop = next.unwrap_or(doc.len());
            match doc.bytes(row, stop) {
                Ok(b) => {
                    bytes += b.len();
                    rows.push((row, b));
                }
                Err(Missing(b)) => {
                    want.push(b);
                    break None;
                }
            }
            match next {
                Some(n) if row < last && bytes < CHUNK => row = n,
                _ => break Some(stop),
            }
        };
        let end = match end {
            Some(e) => e,
            // Stopped at a block to be read: up to the row before it.
            None => match rows.last() {
                Some((r, b)) => r + b.len() as u64,
                None => return,
            },
        };
        let job = Job {
            lang,
            dark: source.dark,
            bg: source.bg,
            more_contrast: source.more_contrast,
            encoding: source.encoding,
            generation: self.generation,
            state,
            exact,
            rows,
            end,
            show: (first, last),
        };
        let (tx, _) = self.worker.get_or_insert_with(|| spawn(self.ctx.clone()));
        if tx.send(job).is_ok() {
            self.busy = true;
        } else {
            self.worker = None;
        }
    }

    fn receive(&mut self) {
        let Some((_, rx)) = &self.worker else { return };
        while let Ok(done) = rx.try_recv() {
            if done.generation != self.generation {
                continue;
            }
            self.busy = false;
            if done.exact {
                for (row, state) in done.states {
                    self.states.insert(row, Some(state));
                }
                self.states.insert(done.end.0, Some(done.end.1));
            } else {
                self.guess = Some(done.end);
            }
            for (row, spans) in done.rows {
                // A guess doesn't replace exact colors.
                if done.exact || !self.rows.get(&row).is_some_and(|(_, exact)| *exact) {
                    self.rows.insert(row, (spans, done.exact));
                }
            }
        }
    }
}

/// A row up to `BACKTRACK` rows before `row`, as far as it is read.
fn back(doc: &mut Doc, mut row: u64) -> u64 {
    for _ in 0..BACKTRACK {
        match doc.prev_row(row) {
            Ok(Some(r)) => row = r,
            _ => break,
        }
    }
    row
}

fn spawn(ctx: egui::Context) -> (Sender<Job>, Receiver<Done>) {
    let (job_tx, job_rx) = mpsc::channel::<Job>();
    let (done_tx, done_rx) = mpsc::channel();
    thread::Builder::new()
        .name("xcmd-highlight".into())
        .spawn(move || {
            let mut worker = Worker::default();
            while let Ok(mut job) = job_rx.recv() {
                // Only the latest job matters.
                while let Ok(next) = job_rx.try_recv() {
                    job = next;
                }
                let Some(done) = worker.run(job) else { continue };
                if done_tx.send(done).is_err() {
                    break;
                }
                // Viewer windows are drawn in the main window's frame.
                ctx.request_repaint_of(egui::ViewportId::ROOT);
            }
        })
        .expect("start the highlighting thread");
    (job_tx, done_rx)
}

#[derive(Default)]
struct Worker {
    session: Option<(String, Session)>,
    theme: Option<(bool, Arc<Theme>)>,
    /// Colors of the theme as shown on the background.
    colors: HashMap<(u32, Color32, bool), Option<Color32>>,
}

impl Worker {
    fn run(&mut self, job: Job) -> Option<Done> {
        let hl = highlighter()?;
        if self.session.as_ref().is_none_or(|(l, _)| *l != job.lang) {
            self.session = Some((job.lang.clone(), hl.session(&job.lang).ok()?));
        }
        if self.theme.as_ref().is_none_or(|(d, _)| *d != job.dark) {
            let theme = hl.registry().theme(if job.dark { "dark-plus" } else { "light-plus" }).ok()?;
            self.theme = Some((job.dark, theme));
            self.colors.clear();
        }
        let (_, session) = self.session.as_mut()?;
        let (_, theme) = self.theme.as_ref()?;
        let mut state = job.state.unwrap_or_else(|| session.initial_state());
        let mut states = Vec::new();
        let mut rows = Vec::new();
        let options = TokenizeOptions { max_line_length: Some(MAX_LINE) };
        let mut text = String::new();
        let mut offsets = Vec::new();
        for (i, (row, bytes)) in job.rows.iter().enumerate() {
            if job.exact && i > 0 && i % EVERY == 0 {
                states.push((*row, state.clone()));
            }
            text.clear();
            offsets.clear();
            job.encoding.for_each_char(bytes, |c, at| {
                if !(c == '\u{FEFF}' && *row == 0 && at == 0) {
                    offsets.push((text.len(), at as u32));
                    text.push(c);
                }
            });
            while text.ends_with(['\n', '\r']) {
                text.pop();
                offsets.pop();
            }
            let line = session.tokenize_line(&text, &state, *row == 0, options);
            state = line.state;
            if *row < job.show.0 || *row > job.show.1 {
                continue;
            }
            let mut spans: Vec<Span> = Vec::new();
            for token in line.tokens.iter().filter(|t| t.start < t.end) {
                let style = session.style(theme, token.scopes);
                let color = match style.color {
                    Some(id) if id != theme.default_foreground_id() => {
                        *self.colors.entry((id.as_u32(), job.bg, job.more_contrast)).or_insert_with(|| {
                            readable(theme.color(id), job.bg, if job.more_contrast { MORE_CONTRAST } else { MIN_CONTRAST })
                        })
                    }
                    _ => None,
                };
                let italic = style.font_style.is_italic();
                if spans.last().is_some_and(|s| s.color == color && s.italic == italic) {
                    continue;
                }
                let k = offsets.partition_point(|&(b, _)| b < token.start);
                let at = offsets.get(k).map_or(bytes.len() as u32, |&(_, at)| at);
                spans.push(Span { at, color, italic });
            }
            rows.push((*row, spans.into()));
        }
        Some(Done { generation: job.generation, exact: job.exact, states, end: (job.end, state), rows })
    }
}

/// A theme's color, made to stand out enough from the background (`None`:
/// the text's own color will do).
fn readable(hex: &str, bg: Color32, target: f32) -> Option<Color32> {
    let c = Color32::from_hex(hex).ok()?;
    let c = Color32::from_rgb(c.r(), c.g(), c.b());
    let toward = if luminance(bg) < 0.5 { Color32::WHITE } else { Color32::BLACK };
    let mut t = 0.0;
    let mut out = c;
    while contrast(out, bg) < target && t < 1.0 {
        t += 0.05;
        out = c.lerp_to_gamma(toward, t);
    }
    Some(out)
}

use crate::theme::{contrast, luminance};

/// A row's cells as text in its colors.
pub fn layout(cells: &[Cell], spans: &[Span], font: &FontId, text: Color32) -> LayoutJob {
    let mut job = LayoutJob::default();
    let mut run = String::new();
    let mut style: Option<Span> = None;
    let format = |s: Option<Span>| TextFormat {
        font_id: font.clone(),
        color: s.and_then(|s| s.color).unwrap_or(text),
        italics: s.is_some_and(|s| s.italic),
        ..Default::default()
    };
    for cell in cells {
        let k = spans.partition_point(|s| s.at <= cell.at);
        let s = k.checked_sub(1).map(|k| spans[k]);
        let same = |a: Option<Span>, b: Option<Span>| a.map(|a| (a.color, a.italic)) == b.map(|b| (b.color, b.italic));
        if !same(s, style) && !run.is_empty() {
            job.append(&run, 0.0, format(style));
            run.clear();
        }
        style = s;
        run.push(cell.ch);
    }
    if !run.is_empty() {
        job.append(&run, 0.0, format(style));
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use xcmd_core::view::doc::BLOCK;

    #[test]
    fn languages_are_found_by_name() {
        for (name, lang) in [
            ("a.json", "json"),
            ("index.html", "html"),
            ("pom.xml", "xml"),
            ("app.js", "javascript"),
            ("App.jsx", "jsx"),
            ("main.ts", "typescript"),
            ("View.tsx", "tsx"),
            ("Main.java", "java"),
            ("Program.cs", "csharp"),
            ("lib.rs", "rust"),
            ("site.css", "css"),
            ("README.md", "markdown"),
        ] {
            assert_eq!(language_of_name(name).as_deref(), Some(lang), "{name}");
        }
        assert_eq!(language_of_name("notes.txt"), None);
        assert_eq!(language_of_name("service.smithy").as_deref(), Some("smithy"));
        assert_eq!(language_of_first_line("<?xml version=\"1.0\"?>").as_deref(), Some("xml"));
    }

    fn doc_of(text: &str) -> Doc {
        let mut doc = Doc::new(text.len() as u64, Encoding::Utf8);
        for (b, chunk) in text.as_bytes().chunks(BLOCK).enumerate() {
            doc.insert(b as u64, Arc::from(chunk));
        }
        doc
    }

    fn rows_of(doc: &mut Doc, from: u64, n: usize) -> Vec<u64> {
        let mut rows = vec![from];
        while rows.len() < n {
            match doc.next_row(*rows.last().unwrap()).unwrap() {
                Some(r) => rows.push(r),
                None => break,
            }
        }
        rows
    }

    /// Prepares until the rows shown have exact colors.
    fn settle(h: &mut Highlight, doc: &mut Doc, shown: &[u64]) {
        let until = Instant::now() + Duration::from_secs(30);
        while !shown.iter().all(|r| h.rows.get(r).is_some_and(|(_, exact)| *exact)) {
            assert!(Instant::now() < until, "highlighting took too long");
            let mut want = Vec::new();
            h.prepare(doc, shown, &mut want);
            assert!(want.is_empty());
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn source(name: &str) -> Source {
        Source {
            file: 1,
            version: 0,
            encoding: Encoding::Utf8,
            name: name.into(),
            language: None,
            dark: true,
            bg: Color32::from_gray(30),
            more_contrast: false,
        }
    }

    #[test]
    fn state_goes_on_from_line_to_line() {
        let text = "fn a() {}\n/* a comment\n   fn b() {}\n*/ fn c() {}\n";
        let mut doc = doc_of(text);
        let mut h = Highlight::new(&egui::Context::default());
        h.set_source(Some(source("x.rs")));
        let shown = rows_of(&mut doc, 0, 5);
        settle(&mut h, &mut doc, &shown);
        let first = |row: u64| h.row(row).unwrap()[0];
        let keyword = first(0);
        assert!(keyword.color.is_some());
        // Inside the comment, `fn` is colored as the comment.
        let comment = first(shown[1]);
        assert_eq!(first(shown[2]).color, comment.color);
        assert_ne!(comment.color, keyword.color);
        // After it, a keyword again.
        let after = h.row(shown[3]).unwrap();
        assert!(after.iter().any(|s| s.at == 3 && s.color == keyword.color), "{after:?}");
    }

    #[test]
    fn smithy_grammar_highlights_and_can_be_selected() {
        let text = "namespace example\nstructure Greeting {\n    message: String\n}\n";
        let mut doc = doc_of(text);
        let mut h = Highlight::new(&egui::Context::default());
        h.set_source(Some(source("service.smithy")));
        assert_eq!(h.language(), Some("smithy"));
        let shown = rows_of(&mut doc, 0, 4);
        settle(&mut h, &mut doc, &shown);
        assert!(h.row(0).unwrap().len() > 1);

        h.set_source(Some(Source { language: Some("json".into()), ..source("service.smithy") }));
        assert_eq!(h.language(), Some("json"));
        h.set_source(Some(Source { language: Some("plaintext".into()), ..source("service.smithy") }));
        assert_eq!(h.language(), None);
        assert!(!h.detecting_language());
    }

    #[test]
    fn far_rows_are_guessed_then_made_exact() {
        // A comment opened at the top runs through the whole file.
        let mut text = String::from("/*\n");
        while text.len() < 2 * QUICK as usize {
            text.push_str("let x = 1;\n");
        }
        let mut doc = doc_of(&text);
        let mut h = Highlight::new(&egui::Context::default());
        h.set_source(Some(source("x.js")));
        let near_end = doc.prev_row(doc.len() - 1).unwrap().unwrap();
        let shown = rows_of(&mut doc, near_end, 1);
        let until = Instant::now() + Duration::from_secs(30);
        while h.row(shown[0]).is_none() {
            assert!(Instant::now() < until);
            h.prepare(&mut doc, &shown, &mut Vec::new());
            thread::sleep(Duration::from_millis(1));
        }
        // The guess starts after the comment's opening: not all one color.
        assert!(h.row(shown[0]).unwrap().len() > 1);
        settle(&mut h, &mut doc, &shown);
        assert_eq!(h.row(shown[0]).unwrap().len(), 1, "inside the comment");
    }

    #[test]
    fn new_source_starts_over() {
        let mut doc = doc_of("{\"a\": 1}\n");
        let mut h = Highlight::new(&egui::Context::default());
        h.set_source(Some(source("a.json")));
        let shown = rows_of(&mut doc, 0, 1);
        settle(&mut h, &mut doc, &shown);
        h.set_source(Some(Source { version: 1, ..source("a.json") }));
        assert!(h.row(0).is_none());
        h.set_source(Some(source("a.txt")));
        h.prepare(&mut doc, &shown, &mut Vec::new());
        assert!(h.lang.is_none() && !h.busy, "nothing to color in plain text");
    }

    #[test]
    fn colors_stand_out_from_the_background() {
        let bg = Color32::from_gray(250);
        let c = readable("#DCDCAA", bg, MIN_CONTRAST).unwrap();
        assert!(contrast(c, bg) >= MIN_CONTRAST);
        let c = readable("#DCDCAA", bg, MORE_CONTRAST).unwrap();
        assert!(contrast(c, bg) >= MORE_CONTRAST);
    }

    #[test]
    fn cells_take_their_spans_colors() {
        let cells: Vec<Cell> = "ab\u{0}cd".chars().enumerate().map(|(i, ch)| Cell { ch, at: i as u32, synthetic: false }).collect();
        let red = Some(Color32::RED);
        let spans = [Span { at: 0, color: None, italic: false }, Span { at: 2, color: red, italic: false }];
        let job = layout(&cells, &spans, &FontId::monospace(13.0), Color32::WHITE);
        assert_eq!(job.text, "ab\u{0}cd");
        assert_eq!(job.sections.len(), 2);
        assert_eq!(job.sections[1].format.color, Color32::RED);
        assert_eq!(job.sections[0].format.color, Color32::WHITE);
    }
}
