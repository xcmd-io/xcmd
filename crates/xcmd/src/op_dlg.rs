//! The dialog of an operation on items: Delete (F8 / Delete, Shift+Delete),
//! Copy (F5), Move (F6), Pack into archive (Alt+F5) and Extract (Alt+F9).
//! It asks first (for Copy, Move and Extract: where to; for Pack: the
//! archive and how), then
//! shows the operation's progress in the same window, asks the plugin's
//! questions (a name clash, a read-only file, a file in use, a drive without
//! a Recycle Bin) and closes when done. Like every dialog it is not modal,
//! and it shows in full what it acts on.
//!
//! Keyboard: Delete's action button has the focus when the dialog opens, so
//! Enter (or Space) confirms; Copy and Move start in the destination field,
//! where Enter starts. In a name clash Enter overwrites, so F5, Enter, Enter
//! copies over what is there; in every other question it skips. Tab moves
//! between fields and buttons; Escape cancels, or stops an operation that is
//! running.

use eframe::egui::{
    self, pos2, vec2, Align2, FontId, Id, Key, Margin, Modifiers, Response, RichText,
    CornerRadius, Sense, Stroke, Ui,
};
use xcmd_protocol::{ask, Choice, ItemInfo};

use crate::dialog::{alt_key, caption, context_box, focus_ring, footer, heading, key_badge, keyed_caption, plain_fill, pointer_state, Button};
use crate::differences::DifferencesForm;
use crate::fmt;
use crate::prompt::{name_selection, Check};
use crate::drives::PlaceIcon;
use crate::theme::Theme;

/// What the system calls its trash.
pub const TRASH: &str = if cfg!(windows) { "Recycle Bin" } else { "Trash" };
pub const TO_TRASH: &str = if cfg!(windows) { "Move to Recycle Bin" } else { "Move to Trash" };

/// Width of Copy and Move windows: a name clash has five buttons.
pub const TRANSFER_WIDTH: f32 = 540.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    /// To the trash, or permanently.
    Delete { trash: bool },
    Copy,
    Move,
    /// Into a new archive (Alt+F5).
    Pack,
    /// What archives hold, out of them (Alt+F9).
    Extract,
    /// What differs in compare mode, to the other side.
    Differences,
}

impl Op {
    /// "Copy", "Move", "Delete".
    pub fn verb(self) -> &'static str {
        match self {
            Op::Delete { .. } => "Delete",
            Op::Copy => "Copy",
            Op::Move => "Move",
            Op::Pack => "Pack",
            Op::Extract => "Extract",
            Op::Differences => "Copy differences",
        }
    }

    /// "copied", "moved", "deleted", "moved to the Recycle Bin".
    pub fn past(self) -> String {
        match self {
            Op::Delete { trash: true } => format!("moved to the {TRASH}"),
            Op::Delete { trash: false } => "deleted".into(),
            Op::Copy => "copied".into(),
            Op::Move => "moved".into(),
            Op::Pack => "packed".into(),
            Op::Extract => "extracted".into(),
            Op::Differences => "copied".into(),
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
    /// What it is drawn as, once running (set as [`OpDialog::icon`] is).
    pub icon: PlaceIcon,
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
        let name_is_none = name.is_none();
        let stem = name.as_deref().map(|n| name_selection(n, is_dir, 0));
        Destination {
            focus: Some(if name.is_some() { 1 } else { 0 }),
            dir,
            name,
            error: None,
            creates: None,
            icon: (name_is_none || is_dir).into(),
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

/// How strongly Pack compresses (`options.level` of the provider).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Store,
    Fast,
    Normal,
    Best,
}

impl Level {
    pub const ALL: [Level; 4] = [Level::Store, Level::Fast, Level::Normal, Level::Best];

    /// The protocol's name ([`xcmd_protocol::level`]).
    pub fn key(self) -> &'static str {
        use xcmd_protocol::level;
        match self {
            Level::Store => level::STORE,
            Level::Fast => level::FAST,
            Level::Normal => level::NORMAL,
            Level::Best => level::BEST,
        }
    }

    /// The level of a protocol name; None for one this doesn't know.
    pub fn from_key(key: &str) -> Option<Level> {
        Level::ALL.into_iter().find(|level| level.key() == key)
    }

    pub fn label(self) -> &'static str {
        match self {
            Level::Store => "Store",
            Level::Fast => "Fast",
            Level::Normal => "Normal",
            Level::Best => "Best",
        }
    }
}

/// A kind of archive Pack can make (a plugin announces it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackFormat {
    /// Without the dot: `zip`, `tar.gz`.
    pub extension: String,
    /// The levels it takes; empty: none (no compression).
    pub levels: Vec<Level>,
    /// It holds exactly one file (`gz`).
    pub one_file: bool,
}

impl PackFormat {
    /// "ZIP", "TAR.GZ".
    pub fn label(&self) -> String {
        self.extension.to_uppercase()
    }
}

/// Pack's choices besides where to: the kind of archive, how to compress,
/// what to leave out.
pub struct PackForm {
    pub level: Level,
    /// Names left out inside the selected folders, as after `|` in the
    /// filter (`target/ .git`).
    pub skip: String,
    /// A folder is among the items (Skip is offered only then).
    pub has_folders: bool,
    /// The archive named is there already: the items are added to it (the
    /// button says Add). Set by the app as the name is typed.
    pub adding: bool,
    /// Whether the originals are deleted once the archive is written (the
    /// button says Move); None where they can't be (not offered).
    pub moving: Option<bool>,
    /// Several items: whether each goes into an archive of its own;
    /// None for one item (not offered).
    pub each: Option<bool>,
    /// The items (names and whether folders), for their own archives' names.
    items: Vec<(String, bool)>,
    /// The name typed for one archive, while each has its own.
    saved_name: Option<String>,
    /// All the kinds the plugins make (`formats` offers those that fit).
    all_formats: Vec<PackFormat>,
    /// Skip's line is open (it starts closed, saying what is set).
    skip_open: bool,
    /// After packing: the names Skip left out (folders with all they
    /// hold), filled by the worker.
    pub left_out: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// One folder: pack what it holds, not the folder itself.
    pub flatten: bool,
    /// Offered only for a single folder.
    pub can_flatten: bool,
    /// Items of search results: whether they keep their folders (their
    /// paths from the searched folder); None elsewhere.
    pub keep_folders: Option<bool>,
    /// Items of search results: the names they would share in the
    /// archive's root without their folders.
    clashes: Vec<String>,
    /// The kinds offered (those of one file only for a single file);
    /// empty while the plugins are asked, or if none makes any.
    formats: Vec<PackFormat>,
    format: usize,
    /// Still asking the plugins what they make.
    loading: bool,
    /// The extension to choose when the formats arrive (the last one used).
    preferred: String,
    /// The name was typed (rather than made from the stem).
    edited: bool,
    /// One file selected: its name, which archives of one file keep whole
    /// (`notes.txt.gz`).
    file: Option<String>,
    /// The name of an archive of several files, without its extension.
    stem: String,
    skip_select: Option<(usize, usize)>,
    skip_focus: bool,
    /// The keyboard is on Skip's line (Enter opens or closes it there).
    skip_line_focus: bool,
}

impl PackForm {
    /// `stem`: the archive's name without extension; `file`: the name of a
    /// single selected file. `formats`: None while the plugins are asked;
    /// `preferred`: the extension chosen last time.
    pub fn new(
        level: Level,
        skip: String,
        can_flatten: bool,
        file: Option<String>,
        stem: String,
        formats: Option<Vec<PackFormat>>,
        preferred: &str,
    ) -> Self {
        let mut form = PackForm {
            level,
            skip,
            flatten: false,
            can_flatten,
            keep_folders: None,
            clashes: Vec::new(),
            formats: Vec::new(),
            format: 0,
            loading: true,
            preferred: preferred.to_owned(),
            edited: false,
            file,
            stem,
            skip_select: None,
            skip_focus: false,
            skip_line_focus: false,
            has_folders: true,
            adding: false,
            moving: None,
            each: None,
            items: Vec::new(),
            saved_name: None,
            all_formats: Vec::new(),
            skip_open: false,
            left_out: Default::default(),
        };
        if let Some(formats) = formats {
            form.offer(formats);
        }
        form
    }

    /// Several `items` (names, whether folders): each into an archive of
    /// its own is offered (off).
    pub fn several(mut self, items: Vec<(String, bool)>) -> Self {
        self.each = Some(false);
        self.has_folders = items.iter().any(|(_, is_dir)| *is_dir);
        self.items = items;
        self
    }

    /// Each into its own archive was turned on or off: the formats that
    /// fit are offered (of one file only if every item is a file), and the
    /// archive's name goes (each has its own) or comes back.
    pub fn set_each(&mut self, name: &mut Option<String>) {
        let on = self.each == Some(true);
        if let Some(format) = self.format() {
            self.preferred = format.extension.clone();
        }
        if !self.loading {
            self.offer(self.all_formats.clone());
        }
        if on {
            self.saved_name = name.take().or_else(|| self.saved_name.take());
        } else {
            // The name typed before, if it still fits the format.
            let saved = self.saved_name.take();
            let fits = |saved: &String| self.format().is_some_and(|f| !f.one_file && strip_extension(saved, &f.extension).is_some());
            let saved = saved.filter(fits);
            *name = Some(saved.unwrap_or_else(|| self.name()));
        }
    }

    /// Each into its own archive: their names, in the items' order (a
    /// folder keeps its whole name, a file drops its last extension unless
    /// the archive holds just it); None otherwise, or with no format yet.
    pub fn each_names(&self) -> Option<Vec<String>> {
        if self.each != Some(true) {
            return None;
        }
        let format = self.format()?;
        Some(self.items.iter().map(|(name, is_dir)| own_archive_name(name, *is_dir, format)).collect())
    }

    /// A format was clicked with no name in the form (each has its own).
    pub fn choose_format(&mut self, i: usize) {
        if i < self.formats.len() {
            self.format = i;
        }
    }

    /// Without the top folder is offered: for one folder, or for each
    /// folder going into its own archive.
    pub fn flatten_offered(&self) -> bool {
        self.can_flatten || (self.each == Some(true) && self.has_folders)
    }

    /// The items are search results: they keep their folders, unless
    /// turned off; `clashes`: the names they would then share.
    pub fn found(mut self, clashes: Vec<String>) -> Self {
        self.keep_folders = Some(true);
        self.clashes = clashes;
        self
    }

    /// The items go in with their folders: search results with it on,
    /// unless a single folder goes without its top or the archive holds
    /// one file.
    pub fn keeps_folders(&self) -> bool {
        self.keep_folders == Some(true) && !self.flattens() && !self.format().is_some_and(|f| f.one_file) && self.each != Some(true)
    }

    fn flattens(&self) -> bool {
        self.flatten_offered() && self.flatten
    }

    /// Search results without their folders, some sharing a name: what's
    /// wrong.
    pub fn clash(&self) -> Option<String> {
        let applies = self.keep_folders == Some(false) && self.each != Some(true);
        (applies && !self.clashes.is_empty()).then(|| clash_message(&self.clashes))
    }

    /// The archive's name in the chosen format (without an extension
    /// until there is one).
    pub fn name(&self) -> String {
        match self.format() {
            Some(format) if format.one_file => match &self.file {
                Some(file) => format!("{file}.{}", format.extension),
                None => format!("{}.{}", self.stem, format.extension),
            },
            Some(format) => format!("{}.{}", self.stem, format.extension),
            None => self.stem.clone(),
        }
    }

    /// The chosen kind; None while the plugins are asked or if none makes
    /// any.
    pub fn format(&self) -> Option<&PackFormat> {
        self.formats.get(self.format)
    }

    /// Still asking the plugins what they make.
    pub fn loading(&self) -> bool {
        self.loading
    }

    /// A single file was selected (archives of one file are offered).
    pub fn single_file(&self) -> bool {
        self.file.is_some()
    }

    /// The extensions offered, and whether each holds one file.
    pub fn extensions(&self) -> Vec<(String, bool)> {
        self.formats.iter().map(|f| (f.extension.clone(), f.one_file)).collect()
    }

    /// The level to ask for: the chosen one if the format takes it, else
    /// Normal (or its first); None for a format without levels.
    pub fn effective_level(&self) -> Option<Level> {
        let levels = &self.format()?.levels;
        if levels.contains(&self.level) {
            Some(self.level)
        } else if levels.contains(&Level::Normal) {
            Some(Level::Normal)
        } else {
            levels.first().copied()
        }
    }

    /// The plugins said what they make (perhaps nothing): offer it, with
    /// the preferred one chosen if it's there, else the first. `name` (the
    /// archive's name in the form) follows, unless it was typed meanwhile.
    pub fn set_formats(&mut self, formats: Vec<PackFormat>, name: &mut String) {
        self.offer(formats);
        if self.edited && self.find_format(name) {
            self.remember_stem(name);
        } else {
            // What was typed without an extension is the stem.
            if self.edited {
                self.stem = name.clone();
            }
            *name = self.name();
        }
    }

    fn offer(&mut self, formats: Vec<PackFormat>) {
        // Archives of one file: for one file, or for files each in its own.
        let files_each = self.each == Some(true) && self.items.iter().all(|(_, is_dir)| !is_dir);
        let one_file = self.file.is_some() || files_each;
        self.all_formats = formats.clone();
        let formats: Vec<PackFormat> = formats.into_iter().filter(|f| one_file || !f.one_file).collect();
        self.format = formats.iter().position(|f| f.extension == self.preferred).unwrap_or(0);
        self.formats = formats;
        self.loading = false;
    }

    /// Format `i` was chosen: the name changes to it.
    fn choose(&mut self, i: usize, name: &mut String) {
        self.remember_stem(name);
        self.format = i;
        *name = self.name();
    }

    /// The name was typed: its extension picks the format.
    pub fn typed(&mut self, name: &str) {
        self.edited = true;
        self.find_format(name);
        self.remember_stem(name);
    }

    /// Chooses the format whose extension `name` has (the longest); false
    /// if it has none of them.
    fn find_format(&mut self, name: &str) -> bool {
        let found = self
            .formats
            .iter()
            .enumerate()
            .filter(|(_, f)| strip_extension(name, &f.extension).is_some())
            .max_by_key(|(_, f)| f.extension.len())
            .map(|(i, _)| i);
        if let Some(i) = found {
            self.format = i;
        }
        found.is_some()
    }

    /// An archive of several files: its name without the extension is what
    /// the other formats use.
    fn remember_stem(&mut self, name: &str) {
        let Some(format) = self.formats.get(self.format) else {
            // No extension to take off yet: the name is the stem.
            self.stem = name.to_owned();
            return;
        };
        if format.one_file {
            return;
        }
        if let Some(stem) = strip_extension(name, &format.extension) {
            self.stem = stem.to_owned();
        }
    }
}

/// The name of an archive of its own for item `name`: a folder keeps its
/// whole name (`v1.2.zip`), a file drops its last extension (`notes.zip`)
/// unless the archive holds just it (`notes.txt.gz`).
pub fn own_archive_name(name: &str, is_dir: bool, format: &PackFormat) -> String {
    let stem = match name.rsplit_once('.') {
        Some((stem, _)) if !is_dir && !format.one_file && !stem.is_empty() => stem,
        _ => name,
    };
    format!("{stem}.{}", format.extension)
}

/// `name` without `.extension` (compared ignoring ASCII case), if it ends
/// with it after something.
fn strip_extension<'a>(name: &'a str, extension: &str) -> Option<&'a str> {
    let at = name.len().checked_sub(extension.len() + 1).filter(|at| *at > 0)?;
    let (stem, tail) = (name.get(..at)?, name.get(at..)?);
    (tail.starts_with('.') && tail[1..].eq_ignore_ascii_case(extension)).then_some(stem)
}

pub struct OpDialog {
    pub op: Op,
    /// One item: its full path and whether it's a folder. Several: the
    /// folder they are in.
    pub path: String,
    pub is_dir: bool,
    /// What `path` is drawn as (the app sets it before each frame).
    pub icon: PlaceIcon,
    pub several: Option<Several>,
    /// Copy and Move: where to. Pack: the archive's folder and name.
    pub dest: Option<Destination>,
    /// Pack: how.
    pub pack: Option<PackForm>,
    /// Extract: how.
    pub extract: Option<ExtractForm>,
    /// Copy differences: what differs, and what of it to copy.
    pub differences: Option<DifferencesForm>,
    /// Copy and Move of search results: whether the items keep their
    /// folders (their paths from the searched folder); None elsewhere.
    pub keep_folders: Option<bool>,
    /// Copy and Move of search results: the names they would share in the
    /// destination without their folders.
    clashes: Vec<String>,
    pub stage: Stage,
    pub done: u64,
    pub total: Option<u64>,
    pub bytes: u64,
    pub total_bytes: Option<u64>,
    pub current: Option<String>,
    pub skipped: u64,
    /// Not started yet: other operations on these drives go first.
    pub waiting: Option<String>,
    /// Delete: what goes are entries of a plugin's list (SFTP's saved
    /// connections), named after it here; only they go, nothing they lead to.
    pub entries_of: Option<String>,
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
            icon: (is_dir || several.is_some()).into(),
            several,
            dest: None,
            pack: None,
            extract: None,
            differences: None,
            keep_folders: None,
            clashes: Vec::new(),
            stage: Stage::Confirm,
            done: 0,
            total: None,
            bytes: 0,
            total_bytes: None,
            current: None,
            skipped: 0,
            waiting: None,
            entries_of: None,
            focus: true,
            has_focus: false,
        }
    }

    pub fn with_destination(mut self, dest: Destination) -> Self {
        self.dest = Some(dest);
        self
    }

    /// Copy or Move of search results: `keep` their folders or not (the
    /// choice of last time); `clashes`: the names they would share without.
    pub fn found(mut self, keep: bool, clashes: Vec<String>) -> Self {
        self.keep_folders = Some(keep);
        self.clashes = clashes;
        self
    }

    /// Search results without their folders, some sharing a name: what's
    /// wrong.
    pub fn clash(&self) -> Option<String> {
        (self.keep_folders == Some(false) && !self.clashes.is_empty()).then(|| clash_message(&self.clashes))
    }

    pub fn with_pack(mut self, pack: PackForm) -> Self {
        self.pack = Some(pack);
        self
    }

    pub fn with_extract(mut self, extract: ExtractForm) -> Self {
        self.extract = Some(extract);
        self
    }

    /// Delete of entries of plugin `of`'s list (its top level): asked and
    /// told as removing them from it, not as deleting folders.
    pub fn removing_entries(mut self, of: String) -> Self {
        self.entries_of = Some(of);
        self
    }

    pub fn trash(&self) -> bool {
        self.op == Op::Delete { trash: true }
    }

    /// The plugin asks something: show it, with its default choice focused
    /// ([`ask::default_choice`]).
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
                Op::Pack => "pack".into(),
                Op::Extract => "extract".into(),
                Op::Differences => "copy".into(),
            };
            return format!("Waiting to {what}");
        }
        if self.entries_of.is_some() {
            return "Removing".into();
        }
        match self.op {
            Op::Delete { trash: true } => format!("Moving to the {TRASH}"),
            Op::Delete { trash: false } => "Deleting".into(),
            Op::Copy => "Copying".into(),
            Op::Move => "Moving".into(),
            Op::Pack => "Packing".into(),
            Op::Extract => "Extracting".into(),
            Op::Differences => "Copying differences".into(),
        }
    }

    /// e.g. "12 of 340 items · 1.2 MB of 40 MB", or "Counting… 1 234 items".
    pub fn progress_text(&self) -> String {
        if let Some(w) = &self.waiting {
            return format!("Other operations on {w} go first");
        }
        // Pack: counting, reading the items, then the plugin writes the
        // archive (it can't say how far along it is).
        if self.op == Op::Pack {
            return match self.total {
                None => "Counting the items…".into(),
                Some(total) if self.done < total => {
                    let mut s = format!("Reading {} of {}", self.done, fmt::plural(total as usize, "file", "files"));
                    if let Some(tb) = self.total_bytes.filter(|&b| b > 0) {
                        s.push_str(&format!("  ·  {} of {}", fmt::size(self.bytes), fmt::size(tb)));
                    }
                    s
                }
                Some(_) => "Writing the archive…".into(),
            };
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
        // Pack: by bytes read; writing the archive has no measure.
        if self.op == Op::Pack {
            if self.done >= total {
                return None;
            }
            return Some(match self.total_bytes.filter(|&b| b > 0) {
                Some(tb) => self.bytes as f32 / tb as f32,
                None => self.done as f32 / total as f32,
            });
        }
        if self.op.is_transfer() || matches!(self.op, Op::Extract | Op::Differences) {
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
            Stage::Confirm if self.differences.is_some() => {
                caption(ui, theme, "From");
                context_box(ui, theme, &self.path, self.icon);
                if let Some(d) = &self.dest {
                    ui.add_space(8.0);
                    caption(ui, theme, "To");
                    context_box(ui, theme, &d.dir, d.icon);
                }
                if let Some(form) = &mut self.differences {
                    let ours = own_window || self.has_focus;
                    (action, self.has_focus) = form.ui(ui, theme, own_window, ours);
                }
            }
            Stage::Confirm if self.dest.is_some() => action = self.transfer_form(ui, theme, own_window, &check),
            Stage::Confirm if self.entries_of.is_some() => {
                let of = self.entries_of.clone().unwrap_or_default();
                let title = match &self.several {
                    Some(s) => format!("Remove these {} from {of}?", s.dirs + s.files),
                    None => format!("Remove this from {of}?"),
                };
                heading(ui, theme, &title);
                self.target(ui, theme);
                ui.add_space(10.0);
                // What is lost (what the plugin saved for them) and what isn't.
                let note = if self.several.is_some() {
                    format!("What {of} saved for them goes and can't be restored; nothing they lead to is deleted.")
                } else {
                    format!("What {of} saved for it goes and can't be restored; nothing it leads to is deleted.")
                };
                ui.label(RichText::new(note).size(12.5).color(theme.muted));
                ui.add_space(16.0);
                // Red, as for what can't be undone.
                let b = footer(ui, theme, own_window, &[Button::plain("Cancel"), Button::danger("Remove")]);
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
                    context_box(ui, theme, &to, d.icon);
                }
                ui.add_space(12.0);
                progress_bar(ui, theme, self.fraction());
                ui.add_space(6.0);
                ui.label(RichText::new(self.progress_text()).size(12.5).color(theme.muted));
                // What it is working on now (one line, shortened at the end);
                // nothing once Pack has read everything.
                let writing = self.op == Op::Pack && self.total.is_some_and(|total| self.done >= total);
                let current = if writing { String::new() } else { self.current.clone().unwrap_or_default() };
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
                    // Enter held down since the form (or the last question)
                    // doesn't answer: each question takes a press of its own.
                    if own_window || self.has_focus {
                        ctx.input_mut(|i| {
                            i.events.retain(|e| !matches!(e, egui::Event::Key { key: Key::Enter | Key::Space, pressed: true, repeat: true, .. }));
                        });
                    }
                    let b = footer(ui, theme, own_window, &buttons);
                    if self.focus {
                        b[ask::default_choice(&q.kind, &q.choices).map_or(0, |i| i + 1)].request_focus();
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
                    _ if self.op == Op::Differences => format!("Not everything could be {past}"),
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
        // Deleting the originals afterwards: Move; into an archive that is
        // there: Add; else Pack.
        let verb = match &self.pack {
            Some(p) if p.moving == Some(true) => "Move",
            Some(p) if p.adding => "Add",
            _ => self.op.verb(),
        };
        let this = match &self.several {
            Some(s) if self.op == Op::Extract => format!("these {} archives", s.files),
            Some(s) => format!("these {}", s.what()),
            None if self.op == Op::Extract => "this archive".to_owned(),
            None if self.is_dir => "this folder".to_owned(),
            None => "this file".to_owned(),
        };
        let field_focus = self.dest.as_ref().is_some_and(|d| d.field_focus) || self.pack.as_ref().is_some_and(|p| p.skip_focus);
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
        let pack_heading = if self.op == Op::Pack { " into an archive" } else { "" };
        heading(ui, theme, &format!("{verb} {this}{pack_heading}"));
        match &self.several {
            None => context_box(ui, theme, &self.path, self.icon),
            Some(s) => {
                caption(ui, theme, "From");
                context_box(ui, theme, &self.path, self.icon);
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
            let label = match self.op {
                Op::Pack => "Archive name",
                _ if d.is_dir => "Folder name there",
                _ => "File name there",
            };
            keyed_caption(ui, theme, label, 'n');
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
            let label = match self.op {
                Op::Pack => "archive name",
                _ if d.is_dir => "folder name there",
                _ => "file name there",
            };
            ctx.accesskit_node_builder(fields[1].id, |b| b.set_label(format!("{what}{label}")));
        }
        if let Some(pack) = &mut self.pack {
            if fields.get(1).is_some_and(|f| f.changed()) {
                if let Some(name) = &d.name {
                    pack.typed(name);
                }
            }
            let each = pack.each;
            let (changed, chosen) = pack_options(ui, theme, pack, &self.path, ours);
            match (chosen, &mut d.name) {
                (Some(i), Some(name)) => {
                    pack.choose(i, name);
                    d.select[1] = Some(name_selection(name, false, 0));
                }
                (Some(i), None) => pack.choose_format(i),
                _ => {}
            }
            if pack.each != each {
                pack.set_each(&mut d.name);
                if let Some(name) = &d.name {
                    d.select[1] = Some(name_selection(name, false, 0));
                }
            }
            if changed || chosen.is_some() {
                d.error = None;
            }
        }
        if let Some(extract) = &mut self.extract {
            if extract_options(ui, theme, extract, ours) {
                d.error = None;
            }
        }
        if let Some(keep) = &mut self.keep_folders {
            if keep_folders_box(ui, theme, keep, "Keep their folders (as found under the searched folder)", ours) {
                d.error = None;
            }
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
        let pack_focus = self.pack.as_ref().is_some_and(|p| p.skip_focus || p.skip_line_focus);
        d.name_focus = fields.get(1).is_some_and(|f| f.has_focus());
        self.has_focus = d.field_focus || pack_focus || b.iter().any(|r| r.has_focus());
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
            None => context_box(ui, theme, &self.path, self.icon),
            Some(s) => {
                caption(ui, theme, if matches!(self.op, Op::Delete { .. }) { "In" } else { "From" });
                context_box(ui, theme, &self.path, self.icon);
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(&s.names).size(12.5).color(theme.muted)).wrap());
            }
        }
    }
}

/// One choice of a row of them (format, compression).
fn segment(ui: &mut Ui, theme: &Theme, label: &str, on: bool, enabled: bool, spoken: String) -> Response {
    let text = if on { RichText::new(label).color(theme.text).strong() } else { RichText::new(label).color(theme.text) };
    let state = pointer_state(ui, ui.next_auto_id());
    // On, under High Contrast: outlined in the highlight, not filled.
    let hc = theme.high_contrast.is_some();
    let fill = if on && !hc { theme.selection } else { plain_fill(theme, state) };
    let stroke = match (on, hc) {
        (true, true) => Stroke::new(2.0_f32, theme.selection),
        (true, false) => Stroke::new(1.0_f32, theme.accent),
        (false, _) => crate::dialog::plain_stroke(theme, state),
    };
    let button = egui::Button::new(text.size(12.5)).fill(fill).stroke(stroke).corner_radius(6).min_size(vec2(58.0, 26.0));
    let r = ui.add_enabled(enabled, button);
    ui.ctx().accesskit_node_builder(r.id, |b| {
        b.set_role(egui::accesskit::Role::RadioButton);
        b.set_label(spoken);
        b.set_toggled(if on { egui::accesskit::Toggled::True } else { egui::accesskit::Toggled::False });
    });
    focus_ring(ui, &r, theme);
    r
}

/// Items (of search results) without their folders would share these
/// names: what's wrong, with the first few. Short enough for one line (the
/// Keep their folders checkbox above it is the way out).
pub fn clash_message(clashes: &[String]) -> String {
    const SHOWN: usize = 3;
    let mut names = clashes.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
    if clashes.len() > SHOWN {
        names.push_str(&format!(" and {} more", clashes.len() - SHOWN));
    }
    format!("Names would repeat: {names}")
}

/// Copy and Move of search results: the "Keep their folders" checkbox
/// (`Alt+K`). Whether it changed.
fn keep_folders_box(ui: &mut Ui, theme: &Theme, keep: &mut bool, label: &str, ours: bool) -> bool {
    ui.add_space(8.0);
    let mut changed = false;
    if alt_key(ui, 'k', ours) {
        *keep = !*keep;
        changed = true;
    }
    let r = ui.checkbox(keep, RichText::new(label).size(12.5).color(theme.text));
    key_badge(ui, theme, r.rect.left(), r.rect.center().y, 'k', Some(r.id));
    changed || r.changed()
}

/// Extract's choices besides where to.
pub struct ExtractForm {
    /// Each archive into a folder named after it (unless it holds one item).
    pub own_folder: bool,
    /// The folder the archive goes to with `own_folder`, for one archive
    /// (for saying so).
    pub folder: Option<String>,
    /// What the extraction did, filled in by its worker.
    pub outcome: std::sync::Arc<std::sync::Mutex<crate::extract::Outcome>>,
}

impl ExtractForm {
    /// `folder`: where one archive goes with its own folder.
    pub fn new(own_folder: bool, folder: Option<String>) -> Self {
        ExtractForm { own_folder, folder, outcome: Default::default() }
    }

    /// What will happen, in a line under the fields.
    pub fn preview(&self) -> String {
        match (&self.folder, self.own_folder) {
            (Some(folder), true) => format!("Goes into folder “{folder}”, or straight in if it holds a single item"),
            (None, true) => "Each goes into a folder named after it, or straight in if it holds a single item".to_owned(),
            (Some(_), false) => "What it holds goes straight into this folder".to_owned(),
            (None, false) => "What they hold goes straight into this folder".to_owned(),
        }
    }
}

/// Extract's choice: into a folder of its own. Whether it changed.
fn extract_options(ui: &mut Ui, theme: &Theme, form: &mut ExtractForm, ours: bool) -> bool {
    let mut changed = false;
    ui.add_space(10.0);
    // Alt+F: into a folder of its own.
    if alt_key(ui, 'f', ours) {
        form.own_folder = !form.own_folder;
        changed = true;
    }
    let label = match &form.folder {
        Some(folder) => format!("Into a folder of its own: {folder}"),
        None => "Each into a folder of its own, named after it".to_owned(),
    };
    let r = ui.checkbox(&mut form.own_folder, RichText::new(label).size(12.5).color(theme.text));
    key_badge(ui, theme, r.rect.left(), r.rect.center().y, 'f', Some(r.id));
    changed |= r.changed();
    changed
}

/// Pack's choices: the kind of archive, compression, names to skip, and
/// for one folder whether it goes in itself or only what it holds. Whether
/// something changed, and the format clicked.
fn pack_options(ui: &mut Ui, theme: &Theme, pack: &mut PackForm, key: &str, ours: bool) -> (bool, Option<usize>) {
    let mut changed = false;
    let mut chosen = None;
    ui.add_space(10.0);
    caption(ui, theme, "Format");
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
        for (i, format) in pack.formats.iter().enumerate() {
            let on = i == pack.format;
            let label = format.label();
            let spoken = if format.one_file { format!("Format: {label}, one file") } else { format!("Format: {label}") };
            if segment(ui, theme, &label, on, true, spoken).clicked() && !on {
                chosen = Some(i);
            }
        }
        if pack.loading {
            ui.label(RichText::new("Asking the plugins which archives they can make…").size(12.0).color(theme.faint));
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
        } else if pack.formats.is_empty() {
            ui.label(RichText::new("No plugin can make archives").size(12.0).color(theme.error));
        }
    });
    ui.add_space(10.0);
    let levels = pack.format().map(|f| f.levels.clone()).unwrap_or_default();
    caption(ui, theme, if levels.is_empty() { "Compression (none in this format)" } else { "Compression" });
    let effective = pack.effective_level();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 0.0);
        for level in Level::ALL {
            let on = effective == Some(level);
            let enabled = levels.contains(&level);
            let r = segment(ui, theme, level.label(), on, enabled, format!("Compression: {}", level.label()));
            if r.clicked() && !on {
                pack.level = level;
                changed = true;
            }
        }
    });
    // Several items: each into its own archive (named as for one item).
    if let Some(each) = &mut pack.each {
        ui.add_space(8.0);
        // Alt+E: each into its own archive.
        if alt_key(ui, 'e', ours) {
            *each = !*each;
            changed = true;
        }
        let r = ui.checkbox(each, RichText::new("Each into its own archive").size(12.5).color(theme.text));
        key_badge(ui, theme, r.rect.left(), r.rect.center().y, 'e', Some(r.id));
        changed |= r.changed();
    }
    if pack.flatten_offered() {
        ui.add_space(8.0);
        // Alt+W: without the top folder.
        if alt_key(ui, 'w', ours) {
            pack.flatten = !pack.flatten;
            changed = true;
        }
        let r = ui.checkbox(&mut pack.flatten, RichText::new("Without the top folder: only what it holds").size(12.5).color(theme.text));
        key_badge(ui, theme, r.rect.left(), r.rect.center().y, 'w', Some(r.id));
        changed |= r.changed();
    }
    // Search results: each item at its path from the searched folder.
    let one_file = pack.format().is_some_and(|f| f.one_file);
    if !pack.flattens() && !one_file && pack.each != Some(true) {
        if let Some(keep) = &mut pack.keep_folders {
            changed |= keep_folders_box(ui, theme, keep, "Keep their folders (as found under the searched folder)", ours);
        }
    }
    // Moving: the originals go once the archive is written (Alt+Shift+F5
    // checks it), where they can be moved.
    if let Some(moving) = &mut pack.moving {
        ui.add_space(8.0);
        // Alt+D: delete the originals afterwards.
        if alt_key(ui, 'd', ours) {
            *moving = !*moving;
            changed = true;
        }
        let r = ui.checkbox(moving, RichText::new("Delete the originals once the archive is written").size(12.5).color(theme.text));
        key_badge(ui, theme, r.rect.left(), r.rect.center().y, 'd', Some(r.id));
        changed |= r.changed();
    }
    // Skip: only inside folders (a selected file always goes in), and not
    // when moving (a folder goes whole or not at all). A line that opens
    // the field, saying what is set, as Find files' Size and date does.
    pack.skip_focus = false;
    pack.skip_line_focus = false;
    if pack.has_folders && pack.moving != Some(true) {
        // Last, under a rule, as in Find files: opening it moves nothing
        // but the buttons.
        ui.add_space(12.0);
        let rule = ui.cursor().top();
        ui.painter().hline(ui.max_rect().x_range(), rule, Stroke::new(1.0_f32, theme.border));
        ui.add_space(6.0);
        // Alt+S opens it, with the keyboard in the field, or closes it.
        let keyed = alt_key(ui, 's', ours);
        if keyed {
            pack.skip_open = !pack.skip_open;
        }
        let summary = match pack.skip.trim() {
            "" => "nothing skipped".to_owned(),
            names => names.to_owned(),
        };
        let line = crate::dialog::disclosure(ui, theme, Id::unique("xcmd-pack-skip-line").with(key), pack.skip_open, "Skip inside the folders", 's', &summary);
        if line.clicked() {
            pack.skip_open = !pack.skip_open;
        }
        if keyed && !pack.skip_open {
            line.request_focus();
        }
        pack.skip_line_focus = line.has_focus();
        if pack.skip_open {
            ui.add_space(6.0);
            let field = text_field(ui, theme, Id::unique("xcmd-pack-skip").with(key), &mut pack.skip, &mut pack.skip_select);
            if keyed {
                field.request_focus();
            }
            const HINT: &str = "Names separated by spaces; a folder ends with /, e.g. .git target/ *.tmp";
            ui.ctx().accesskit_node_builder(field.id, |b| {
                b.set_label("Names to skip inside the folders");
                b.set_description(HINT);
            });
            pack.skip_focus = field.has_focus();
            changed |= field.changed();
            ui.add_space(4.0);
            ui.add(egui::Label::new(RichText::new(HINT).size(12.0).color(theme.muted)).wrap());
        }
    }
    (changed, chosen)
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

/// The line under a form: a problem (red, with a mark), or a preview. A
/// long one wraps, and takes the lines it needs.
fn status_line(ui: &mut Ui, theme: &Theme, problem: Option<&str>, preview: Option<&str>, key: &str) {
    let width = ui.available_width();
    // Problems are indented past their mark.
    let (text, color, indent) = match (problem, preview) {
        (Some(msg), _) => (Some(msg), theme.error, 20.0),
        (None, Some(p)) => (Some(p), theme.muted, 0.0),
        (None, None) => (None, theme.muted, 0.0),
    };
    let galley = text.map(|t| ui.fonts_mut(|f| f.layout(t.to_owned(), FontId::proportional(12.5), color, width - indent)));
    let height = galley.as_ref().map_or(0.0, |g| g.size().y + 2.0).max(18.0);
    let (line, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let painter = ui.painter();
    // The first line's middle, where a one-line message sits.
    let middle = line.top() + 9.0;
    if let Some(msg) = problem {
        let c = pos2(line.left() + 7.0, middle);
        painter.circle_filled(c, 7.0, theme.error);
        painter.text(c, Align2::CENTER_CENTER, "!", FontId::proportional(11.0), theme.raised);
        ui.ctx().accesskit_node_builder(Id::unique("xcmd-op-status").with(key), |b| {
            b.set_role(egui::accesskit::Role::Status);
            b.set_live(egui::accesskit::Live::Polite);
            b.set_label(msg.to_owned());
        });
    }
    if let Some(galley) = galley {
        painter.galley(pos2(line.left() + indent, middle - 8.0), galley, color);
    }
}

/// A thin bar; `None` while the total isn't known (counting).
pub(crate) fn progress_bar(ui: &mut Ui, theme: &Theme, fraction: Option<f32>) {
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

/// The plugin's question, in a box with a colored edge, the two items of a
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
                let mine = match op {
                    Op::Move => "Moving",
                    Op::Extract => "Extracting",
                    _ => "Copying",
                };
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

    /// What Enter answers to a question of `kind`, pressed (or held down
    /// since before the question came).
    fn enter_answers(kind: &str, choices: &[&str], held: bool) -> Option<String> {
        let ctx = egui::Context::default();
        let theme = Theme::light();
        let mut dlg = OpDialog::new(Op::Copy, "a.txt".into(), false, None);
        let enter = |pressed| egui::Event::Key { key: Key::Enter, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE };
        let frame = |dlg: &mut OpDialog, events| {
            let mut answer = None;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(700.0, 600.0))),
                events,
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                crate::dialog::fill_window(ui, &theme, |ui| {
                    if let Some(OpAction::Answer { choice, .. }) = dlg.ui(ui, &theme, true, |_, _| Ok(None)) {
                        answer = Some(choice);
                    }
                });
            })
            .drop_without_applying_deltas();
            answer
        };
        dlg.stage = Stage::Running;
        frame(&mut dlg, if held { vec![enter(true)] } else { vec![] });
        dlg.ask(Question {
            q: 1,
            kind: kind.into(),
            message: "?".into(),
            choices: choices.iter().map(|c| Choice::new(c, c)).collect(),
            all_allowed: true,
            for_all: false,
            src: None,
            dst: None,
        });
        assert_eq!(frame(&mut dlg, vec![]), None);
        frame(&mut dlg, vec![enter(true)])
    }

    #[test]
    fn enter_overwrites_in_a_name_clash_and_skips_elsewhere() {
        let clash = ["overwrite", "overwrite_older", "skip"];
        assert_eq!(enter_answers(ask::EXISTS, &clash, false).as_deref(), Some("overwrite"));
        assert_eq!(enter_answers(ask::EXISTS, &["keep_both", "skip"], false).as_deref(), Some("skip"));
        assert_eq!(enter_answers(ask::READONLY, &["delete", "skip"], false).as_deref(), Some("skip"));
        assert_eq!(enter_answers(ask::NO_TRASH, &["delete", "skip"], false).as_deref(), Some("skip"));
        assert_eq!(enter_answers(ask::ERROR, &["retry", "skip"], false).as_deref(), Some("skip"));
        // Enter held down since the form overwrites nothing.
        assert_eq!(enter_answers(ask::EXISTS, &clash, true), None);
    }
}
