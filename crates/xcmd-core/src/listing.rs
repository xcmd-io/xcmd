//! The model behind one panel.
//!
//! A [`Listing`] starts from the cached rows of a directory (if any), marked
//! *stale*. As fresh entries stream in from the plugin they replace or extend
//! the stale rows; when the plugin reports `done`, rows that were not seen
//! again are dropped. The UI can therefore show a full, usable list at once
//! and converge to the truth while the plugin is still reading.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;

use xcmd_protocol::{ColumnDef, ColumnType, DetailItem, Entry, NameRules, PluginInfo, Value};

use crate::cache::CachedDir;
use crate::columns::ColumnPrefs;
use crate::search::NameFilter;

/// The plugin's columns, with where each one's value lives. In display
/// order: the plugin's, or the user's once column settings are applied
/// ([`Columns::with_prefs`]).
#[derive(Debug, Clone, Default)]
pub struct Columns {
    pub defs: Vec<ColumnDef>,
    /// Per column: index into `Entry::values` (None for derived and lazy columns).
    pub slots: Vec<Option<usize>>,
}

impl Columns {
    pub fn new(defs: Vec<ColumnDef>) -> Self {
        let info = PluginInfo {
            props: Vec::new(),
            layouts: Vec::new(),
            root_item_icon: None,
            root_columns: Vec::new(),
            name: String::new(),
            version: None,
            protocol: 0,
            sep: String::new(),
            home: String::new(),
            root_name: None,
            root_icon: None,
            columns: defs,
            ops: Vec::new(),
            names: NameRules::basic(""),
            local: false,
            container: None,
            package: None,
            contribution: None,
            roles: Vec::new(),
            actions: Vec::new(),
        };
        let slots = info.value_slots();
        Columns { defs: info.columns, slots }
    }

    /// The plugin's columns (`declared`, as in `hello`) with the user's
    /// settings applied: reordered, shown or hidden, widths set. Each column
    /// keeps the value slot it has in the plugin's order, since items send
    /// their values in that order.
    pub fn with_prefs(declared: Vec<ColumnDef>, prefs: &ColumnPrefs) -> Self {
        let plain = Columns::new(declared);
        if prefs.is_empty() {
            return plain;
        }
        let (defs, slots) = prefs.apply(&plain.defs).into_iter().map(|(i, def)| (def, plain.slots[i])).unzip();
        Columns { defs, slots }
    }

    pub fn find(&self, key: &str) -> Option<usize> {
        self.defs.iter().position(|c| c.key == key)
    }

    /// First column of the given type.
    pub fn of_type(&self, kind: ColumnType) -> Option<usize> {
        self.defs.iter().position(|c| c.kind == kind)
    }

    pub fn has_lazy(&self) -> bool {
        self.defs.iter().any(|c| c.lazy)
    }

    /// The value of column `col` for a row: from the item, from `details`
    /// (lazy columns), or `None` for derived columns (name, ext).
    /// A folder's Size is its added-up size, once known (see
    /// [`Row::folder_size`]): in the first Size column only (a drive's Free
    /// is no size of what it holds).
    pub fn value<'a>(&self, row: &'a Row, col: usize) -> Option<&'a Value> {
        let def = &self.defs[col];
        if def.kind == ColumnType::Size && row.entry.is_dir() && self.of_type(ColumnType::Size) == Some(col) {
            if let Some(f) = &row.folder_size {
                return Some(&f.bytes);
            }
        }
        if def.lazy {
            return row.detail(&def.key);
        }
        self.slots[col].map(|slot| row.entry.value(slot))
    }
}

/// Splits a name into stem and extension: the part after the last dot, not
/// for folders, not for dot-files (`.gitignore`), not for a trailing dot.
/// `archive.tar.gz` gives `("archive.tar", "gz")`.
pub fn split_ext(name: &str, is_dir: bool) -> (&str, &str) {
    if is_dir {
        return (name, "");
    }
    // Find files lists items with their folder (`src.d\main.c`): a dot in
    // the folder is no extension.
    let start = name.rfind(['/', '\\']).map_or(0, |i| i + 1);
    match name[start..].rfind('.').map(|i| start + i) {
        Some(i) if i > start && i + 1 < name.len() => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

#[derive(Debug, Clone)]
pub struct Row {
    pub entry: Entry,
    /// Lower-cased name, used for sorting.
    pub key: String,
    /// Values of lazy columns from a `details` request, once it answered.
    pub details: Option<Vec<(String, Value)>>,
    /// Confirmed by the current read (false = shown from cache).
    pub fresh: bool,
    /// A folder's size, added up by the plugin (`size`): shown in its Size
    /// column. Kept while the folder is read again.
    pub folder_size: Option<FolderSize>,
    /// When it arrived, in the last read (the order of [`AS_LISTED`]).
    pub listed: usize,
}

/// What is in a folder, as the plugin added it up.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderSize {
    /// Bytes, as a value of the Size column (null until the first answer).
    pub bytes: Value,
    pub files: u64,
    pub folders: u64,
    /// The whole: no longer being added up.
    pub complete: bool,
    /// Not added up now: from the folder size cache, found then (shown as
    /// cached, with its age).
    pub cached: Option<std::time::SystemTime>,
}

impl FolderSize {
    /// Being added up, nothing known yet.
    pub fn pending() -> FolderSize {
        FolderSize { bytes: Value::Null, files: 0, folders: 0, complete: false, cached: None }
    }
}

impl Row {
    fn new(entry: Entry, fresh: bool) -> Self {
        let key = entry.name.to_lowercase();
        Row { entry, key, details: None, fresh, folder_size: None, listed: 0 }
    }

    pub fn detail(&self, key: &str) -> Option<&Value> {
        self.details.as_ref()?.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Lower-case extension ("" for none and for directories).
    pub fn ext(&self) -> &str {
        split_ext(&self.key, self.entry.is_dir()).1
    }
}

/// The sort key of "as listed": the items in the order they were read,
/// sorted by no column (no header shows it). No column's key can be it.
pub const AS_LISTED: &str = "-";

/// Sort order: a column (by key) and a direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sort {
    pub column: String,
    pub descending: bool,
}

impl Default for Sort {
    fn default() -> Self {
        Sort { column: "name".into(), descending: false }
    }
}

impl Sort {
    /// The items in the order they were read ([`AS_LISTED`]).
    pub fn as_listed() -> Self {
        Sort { column: AS_LISTED.into(), descending: false }
    }

    /// Clicking the same column again flips the direction.
    pub fn toggled(&self, column: &str) -> Sort {
        if self.column == column {
            Sort { column: column.into(), descending: !self.descending }
        } else {
            Sort { column: column.into(), descending: false }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadState {
    Loading,
    Complete,
    /// The user stopped the read; rows read so far (and cached ones) stay.
    Cancelled,
    Failed(String),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub dirs: usize,
    pub files: usize,
    pub bytes: u64,
    pub hidden: usize,
    /// Not shown because of the filter (hidden items not counted again).
    pub filtered: usize,
}

pub struct Listing {
    pub path: String,
    /// Parent as reported by the plugin (authoritative once known).
    pub parent: Option<String>,
    /// The layout (set of columns) its `location` named, as named: what it
    /// means depends on the plugin (see `PluginInfo::layout_at`). Kept with
    /// the rows, whose values are that layout's.
    pub layout: Option<String>,
    pub state: LoadState,
    rows: Vec<Row>,
    index: HashMap<String, usize>,
    /// Indices into `rows`, sorted and filtered — what the UI shows.
    view: Vec<usize>,
    dirty: bool,
    sort: Sort,
    columns: Arc<Columns>,
    show_hidden: bool,
    /// Only items it accepts are shown.
    filter: Option<NameFilter>,
    stats: Stats,
    /// Where the initial rows came from: `None` = nothing cached,
    /// `Some(true)` = a complete earlier read, `Some(false)` = a partial one.
    pub cached: Option<bool>,
    /// The folder doesn't exist (the plugin answered `not_found`): there is
    /// nothing in it, which compare mode tells apart from not being able
    /// to read it.
    pub missing: bool,
    /// Changes each time the view is rebuilt, so what was worked out from
    /// view positions (compare mode's pairs) knows when to work it out again.
    generation: u64,
    /// The next item read gets this place (`Row::listed`).
    arrivals: usize,
}

impl Listing {
    pub fn new(path: String, cached: Option<CachedDir>, sort: Sort, show_hidden: bool, columns: Arc<Columns>) -> Self {
        let cached_flag = cached.as_ref().map(|c| c.complete);
        let layout = cached.as_ref().and_then(|c| c.layout.clone());
        let (rows, parent) = match cached {
            Some(c) => (
                c.rows
                    .into_iter()
                    .map(|mut r| {
                        r.fresh = false;
                        r
                    })
                    .collect(),
                c.parent,
            ),
            None => (Vec::new(), None),
        };
        let mut l = Listing {
            path,
            parent,
            layout,
            state: LoadState::Loading,
            rows,
            index: HashMap::new(),
            view: Vec::new(),
            dirty: true,
            sort,
            columns,
            show_hidden,
            filter: None,
            stats: Stats::default(),
            cached: cached_flag,
            missing: false,
            generation: 0,
            arrivals: 0,
        };
        // Read again, the items take places after those kept from before.
        l.arrivals = l.rows.iter().map(|r| r.listed + 1).max().unwrap_or(0);
        l.refresh_view();
        l
    }

    /// A listing of rows kept as they were (a search's results shown again
    /// from the cache): complete, and nothing to read.
    pub fn kept(path: String, kept: CachedDir, sort: Sort, show_hidden: bool, columns: Arc<Columns>) -> Self {
        let mut l = Listing::new(path, Some(kept), sort, show_hidden, columns);
        for r in &mut l.rows {
            r.fresh = true;
        }
        l.state = LoadState::Complete;
        l.cached = None;
        l.refresh_view();
        l
    }

    /// A listing that failed before anything could be read.
    pub fn failed(path: String, message: String) -> Self {
        let mut l = Listing::new(path, None, Sort::default(), false, Arc::default());
        l.state = LoadState::Failed(message);
        l
    }

    pub fn is_loading(&self) -> bool {
        self.state == LoadState::Loading
    }

    /// Number of visible rows.
    pub fn len(&self) -> usize {
        self.view.len()
    }

    pub fn is_empty(&self) -> bool {
        self.view.is_empty()
    }

    /// Total rows, including hidden ones.
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Visible row at view position `i`.
    pub fn get(&self, i: usize) -> Option<&Row> {
        self.view.get(i).map(|&r| &self.rows[r])
    }

    /// View position of the row called `name`.
    pub fn position_of(&self, name: &str) -> Option<usize> {
        let r = *self.index.get(name)?;
        self.view.iter().position(|&v| v == r)
    }

    /// All rows, also those hidden or filtered out, in no particular order.
    pub fn all_rows(&self) -> impl Iterator<Item = &Row> {
        self.rows.iter()
    }

    pub fn row_by_name(&self, name: &str) -> Option<&Row> {
        self.index.get(name).map(|&i| &self.rows[i])
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn sort(&self) -> &Sort {
        &self.sort
    }

    pub fn columns(&self) -> &Arc<Columns> {
        &self.columns
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Changes whenever the view (what `get` returns at each position) may
    /// have changed.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The sort column, if it is a lazy one (its values come from `details`).
    pub fn lazy_sort_column(&self) -> Option<usize> {
        self.columns.find(&self.sort.column).filter(|&c| self.columns.defs[c].lazy)
    }

    pub fn set_sort(&mut self, sort: Sort) {
        if self.sort != sort {
            self.sort = sort;
            self.dirty = true;
        }
    }

    /// Uses other column settings for the same plugin's columns (shown,
    /// order, widths). Rows keep their values: those are by plugin order.
    pub fn set_columns(&mut self, columns: Arc<Columns>) {
        self.columns = columns;
    }

    pub fn set_show_hidden(&mut self, show: bool) {
        if self.show_hidden != show {
            self.show_hidden = show;
            self.dirty = true;
        }
    }

    /// Shows only the items `filter` accepts (None: all of them).
    pub fn set_filter(&mut self, filter: Option<NameFilter>) {
        if self.filter != filter {
            self.filter = filter;
            self.dirty = true;
        }
    }

    pub fn filter(&self) -> Option<&NameFilter> {
        self.filter.as_ref()
    }

    /// Would this row be shown as far as the filter goes?
    pub fn filter_accepts(&self, row: &Row) -> bool {
        self.filter.as_ref().is_none_or(|f| f.accepts(&row.entry.name, row.entry.is_dir()))
    }

    /// Merges a batch of fresh entries. The view is not updated until
    /// [`refresh_view`](Self::refresh_view) so the UI can throttle re-sorting.
    pub fn apply_items(&mut self, items: Vec<Entry>) {
        if items.is_empty() {
            return;
        }
        for e in items {
            let listed = self.arrivals;
            self.arrivals += 1;
            match self.index.get(&e.name) {
                Some(&i) => {
                    let row = &mut self.rows[i];
                    // Lazy values (e.g. a DLL's version) stay valid while the item is unchanged.
                    let same = row.entry.kind == e.kind && row.entry.values == e.values;
                    if !same {
                        row.details = None;
                    }
                    if !e.is_dir() {
                        row.folder_size = None;
                    }
                    row.entry = e;
                    row.fresh = true;
                    row.listed = listed;
                }
                None => {
                    self.index.insert(e.name.clone(), self.rows.len());
                    let mut row = Row::new(e, true);
                    row.listed = listed;
                    self.rows.push(row);
                }
            }
        }
        self.dirty = true;
    }

    /// Sets the size of folder `name` (while it is added up, and when it
    /// is). False if there is no such folder.
    pub fn set_folder_size(&mut self, name: &str, size: FolderSize) -> bool {
        let Some(&i) = self.index.get(name) else { return false };
        let row = &mut self.rows[i];
        if !row.entry.is_dir() {
            return false;
        }
        row.folder_size = Some(size);
        self.dirty = true; // sorted by size, it may move
        true
    }

    /// Drops the size of folder `name` if it is still being added up (the
    /// request ended without finishing it).
    pub fn forget_unfinished_size(&mut self, name: &str) {
        let Some(&i) = self.index.get(name) else { return };
        let row = &mut self.rows[i];
        if row.folder_size.as_ref().is_some_and(|f| !f.complete) {
            row.folder_size = None;
            self.dirty = true;
        }
    }

    /// What the folder holds directly, as sizes are added up (a link counts
    /// as a file of no bytes), and the names of its folders: what the folder
    /// size cache checks a cached total against.
    pub fn direct(&self) -> (crate::size_cache::Direct, Vec<&str>) {
        let mut d = crate::size_cache::Direct::default();
        let mut folders = Vec::new();
        let size = self.columns.of_type(ColumnType::Size).and_then(|c| self.columns.slots[c]);
        for r in &self.rows {
            if r.entry.is_dir() && !r.entry.link {
                d.folders += 1;
                folders.push(r.entry.name.as_str());
            } else {
                d.files += 1;
                if !r.entry.link {
                    d.bytes += size.and_then(|slot| r.entry.value(slot).as_i64()).unwrap_or(0).max(0) as u64;
                }
            }
        }
        (d, folders)
    }

    /// Folders with no size of their own get what `cached` has for them
    /// (by name), shown as cached. True if any did.
    pub fn apply_cached_sizes(&mut self, mut cached: impl FnMut(&str) -> Option<crate::size_cache::CachedSize>) -> bool {
        let mut any = false;
        for row in &mut self.rows {
            if !row.entry.is_dir() || row.entry.link || row.folder_size.is_some() {
                continue;
            }
            if let Some(c) = cached(&row.entry.name) {
                let bytes = Value::Int(c.bytes.min(i64::MAX as u64) as i64);
                row.folder_size = Some(FolderSize { bytes, files: c.files, folders: c.folders, complete: true, cached: Some(c.at) });
                any = true;
            }
        }
        if any {
            self.dirty = true;
        }
        any
    }

    /// Drops the sizes that came from the folder size cache (Ctrl+R), and
    /// says whose they were.
    pub fn forget_cached_sizes(&mut self) -> Vec<String> {
        let mut names = Vec::new();
        self.retain_cached_sizes(|name| {
            names.push(name.to_owned());
            false
        });
        names
    }

    /// Keeps the sizes from the folder size cache that `keep` (given the
    /// row's name) says yes to; true if any went.
    pub fn retain_cached_sizes(&mut self, mut keep: impl FnMut(&str) -> bool) -> bool {
        let mut any = false;
        for row in &mut self.rows {
            if row.folder_size.as_ref().is_some_and(|f| f.cached.is_some()) && !keep(&row.entry.name) {
                row.folder_size = None;
                any = true;
            }
        }
        if any {
            self.dirty = true;
        }
        any
    }

    /// The plugin finished reading: drop rows that no longer exist.
    pub fn finish(&mut self, parent: Option<String>) {
        let before = self.rows.len();
        self.rows.retain(|r| r.fresh);
        self.parent = parent;
        self.state = LoadState::Complete;
        self.dirty = true;
        // Rows are gone: the view (positions in the rows) is made again at
        // once, or it would point past them.
        if self.rows.len() != before {
            self.refresh_view();
        }
    }

    /// The folder was read again beside this listing (which stayed as it
    /// was meanwhile): `items` are all it holds now. False if that is what
    /// was here already.
    pub fn replace_items(&mut self, items: Vec<Entry>) -> bool {
        let same = items.len() == self.rows.len()
            && items.iter().all(|e| self.row_by_name(&e.name).is_some_and(|r| r.entry == *e));
        if same {
            return false;
        }
        for row in &mut self.rows {
            row.fresh = false;
        }
        self.arrivals = 0;
        self.apply_items(items);
        self.rows.retain(|r| r.fresh);
        self.refresh_view();
        true
    }

    /// Removes rows by name (an item renamed or deleted by an operation).
    /// Returns how many there were. The view is rebuilt at once: it holds
    /// positions in the rows, which would otherwise point past the end.
    pub fn remove_rows(&mut self, names: &[&str]) -> usize {
        let before = self.rows.len();
        self.rows.retain(|r| !names.contains(&r.entry.name.as_str()));
        let removed = before - self.rows.len();
        if removed > 0 {
            self.refresh_view();
        }
        removed
    }

    /// The folder does not exist: forget every row, cached or fresh.
    pub fn clear_rows(&mut self) {
        self.rows.clear();
        // (With the view, which would point past them.)
        self.refresh_view();
    }

    /// The user cancelled the read; rows already shown stay visible, and the
    /// listing is cached as partial.
    pub fn cancel(&mut self) {
        self.state = LoadState::Cancelled;
        self.dirty = true;
    }

    /// Reading failed; rows already shown (cached or fresh) stay visible.
    pub fn fail(&mut self, message: String) {
        self.state = LoadState::Failed(message);
        self.dirty = true;
    }

    /// Stores lazy values. When sorting by a lazy column the view needs
    /// re-sorting, so the listing becomes dirty.
    pub fn apply_details(&mut self, items: Vec<DetailItem>) {
        let mut changed = false;
        for it in items {
            if let Some(&i) = self.index.get(&it.name) {
                self.rows[i].details = Some(it.values);
                changed = true;
            }
        }
        if changed && self.lazy_sort_column().is_some() {
            self.dirty = true;
        }
    }

    fn rebuild_index(&mut self) {
        self.index.clear();
        self.index.reserve(self.rows.len());
        for (i, r) in self.rows.iter().enumerate() {
            self.index.insert(r.entry.name.clone(), i);
        }
    }

    /// Sorts, filters and recomputes statistics.
    pub fn refresh_view(&mut self) {
        let by = SortBy::resolve(&self.sort, &self.columns);
        let (columns, descending) = (&self.columns, self.sort.descending);
        self.rows.sort_unstable_by(|a, b| compare(a, b, &by, columns, descending));
        let size_slot = columns.of_type(ColumnType::Size).and_then(|c| columns.slots[c]);
        self.rebuild_index();
        let mut stats = Stats::default();
        self.view.clear();
        self.view.reserve(self.rows.len());
        for (i, r) in self.rows.iter().enumerate() {
            if r.entry.hidden && !self.show_hidden {
                stats.hidden += 1;
                continue;
            }
            if let Some(f) = &self.filter {
                if !f.accepts(&r.entry.name, r.entry.is_dir()) {
                    stats.filtered += 1;
                    continue;
                }
            }
            if r.entry.is_dir() {
                stats.dirs += 1;
            } else {
                stats.files += 1;
                if let Some(slot) = size_slot {
                    stats.bytes += r.entry.value(slot).as_i64().unwrap_or(0).max(0) as u64;
                }
            }
            self.view.push(i);
        }
        self.stats = stats;
        self.dirty = false;
        // Unique across listings: a new listing (another folder) never has
        // the number an old one had.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.generation = NEXT.fetch_add(1, AtomicOrdering::Relaxed);
    }

    /// Copies the rows into a cache entry (used when another panel shows
    /// the same folder).
    pub fn to_cached(&self) -> CachedDir {
        let mut rows = self.rows.clone();
        drop_unfinished_sizes(&mut rows);
        CachedDir { rows, parent: self.parent.clone(), complete: self.state == LoadState::Complete, layout: self.layout.clone() }
    }

    /// Turns the listing into a cache entry without copying rows.
    pub fn into_cached(self) -> CachedDir {
        let complete = self.state == LoadState::Complete;
        let mut rows = self.rows;
        drop_unfinished_sizes(&mut rows);
        CachedDir { rows, parent: self.parent, complete, layout: self.layout }
    }
}

/// Sizes still being added up are not cached: no one would finish them.
fn drop_unfinished_sizes(rows: &mut [Row]) {
    for row in rows {
        if row.folder_size.as_ref().is_some_and(|f| !f.complete) {
            row.folder_size = None;
        }
    }
}

/// What a sort key resolves to for the current columns.
enum SortBy {
    Name,
    Ext,
    /// As read ([`AS_LISTED`]).
    Listed,
    /// Any other column, by index; compared according to its type.
    Column(usize),
}

impl SortBy {
    fn resolve(sort: &Sort, columns: &Columns) -> SortBy {
        match columns.find(&sort.column) {
            Some(c) => match columns.defs[c].kind {
                ColumnType::Name => SortBy::Name,
                ColumnType::Ext => SortBy::Ext,
                _ => SortBy::Column(c),
            },
            None if sort.column == AS_LISTED => SortBy::Listed,
            // Unknown key (e.g. another plugin's): by name.
            None if sort.column == "ext" => SortBy::Ext,
            None => SortBy::Name,
        }
    }
}

fn compare(a: &Row, b: &Row, by: &SortBy, columns: &Columns, descending: bool) -> Ordering {
    let (da, db) = (a.entry.is_dir(), b.entry.is_dir());
    if da != db {
        // Folders always come first, regardless of direction.
        return if da { Ordering::Less } else { Ordering::Greater };
    }
    // Natural order on the lower-cased full name (with extension); the exact
    // name breaks ties so the order is total (e.g. "Readme" vs "README").
    let by_name = || natural_cmp(&a.key, &b.key).then_with(|| a.entry.name.cmp(&b.entry.name));
    let primary = match *by {
        SortBy::Name => by_name(),
        SortBy::Ext => natural_cmp(a.ext(), b.ext()),
        SortBy::Listed => a.listed.cmp(&b.listed),
        SortBy::Column(c) => compare_values(columns.value(a, c), columns.value(b, c)),
    };
    // The direction applies to the chosen column only: items equal in it
    // are always listed by name, A to Z.
    let primary = if descending { primary.reverse() } else { primary };
    primary.then_with(by_name)
}

/// One sort order for the rows of two listings together, each row with its
/// own listing's columns (compare mode lists both folders' items as one
/// list). Ordered as a listing orders its rows: folders first, the column
/// in its direction, then by name.
pub struct CrossSort {
    by: CrossBy,
    column: String,
    /// The column's type, where the deciding listing has it: a listing
    /// without a column of that key uses its first column of that type
    /// (another plugin's Size column may have another key).
    kind: Option<ColumnType>,
    descending: bool,
}

#[derive(Clone, Copy)]
enum CrossBy {
    Name,
    Ext,
    /// A column's values (each listing has its own column of that key).
    Value,
}

impl CrossSort {
    /// What `sort` means is decided once, from the first listing's columns
    /// (or the second's, if only that one has the column), so that every
    /// two rows compare the same way: the order is total.
    pub fn new(sort: &Sort, a: &Columns, b: &Columns) -> Self {
        let resolve = |c: &Columns| match SortBy::resolve(sort, c) {
            // Two listings read apart have no one order: by name.
            SortBy::Name | SortBy::Listed => CrossBy::Name,
            SortBy::Ext => CrossBy::Ext,
            SortBy::Column(_) => CrossBy::Value,
        };
        let decides = if a.find(&sort.column).is_some() || b.find(&sort.column).is_none() { a } else { b };
        let kind = decides.find(&sort.column).map(|c| decides.defs[c].kind);
        CrossSort { by: resolve(decides), column: sort.column.clone(), kind, descending: sort.descending }
    }

    fn value<'a>(&self, row: &'a Row, columns: &Columns) -> Option<&'a Value> {
        let c = columns.find(&self.column).or_else(|| columns.of_type(self.kind?))?;
        match columns.defs[c].kind {
            ColumnType::Name | ColumnType::Ext => None,
            _ => columns.value(row, c),
        }
    }

    pub fn cmp(&self, a: &Row, ca: &Columns, b: &Row, cb: &Columns) -> Ordering {
        let (da, db) = (a.entry.is_dir(), b.entry.is_dir());
        if da != db {
            return if da { Ordering::Less } else { Ordering::Greater };
        }
        let by_name = || natural_cmp(&a.key, &b.key).then_with(|| a.entry.name.cmp(&b.entry.name));
        let primary = match self.by {
            CrossBy::Name => by_name(),
            CrossBy::Ext => natural_cmp(a.ext(), b.ext()),
            CrossBy::Value => compare_values(self.value(a, ca), self.value(b, cb)),
        };
        let primary = if self.descending { primary.reverse() } else { primary };
        primary.then_with(by_name)
    }
}

/// Missing values first; numbers by value; text (and versions) naturally,
/// ignoring case; numbers before text.
fn compare_values(a: Option<&Value>, b: Option<&Value>) -> Ordering {
    let a = a.filter(|v| !v.is_null());
    let b = b.filter(|v| !v.is_null());
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(x), Some(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(p), Some(q)) => p.total_cmp(&q),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => {
                let (p, q) = (x.as_str().unwrap_or(""), y.as_str().unwrap_or(""));
                natural_cmp(&p.to_lowercase(), &q.to_lowercase())
            }
        },
    }
}

/// "Natural" string order: runs of digits compare by their numeric value,
/// so `file2` < `file10` and `v1.9` < `v1.10`. Numbers of any length work
/// (no overflow). When numbers are equal but written differently, fewer
/// leading zeros come first (`1` < `01`), decided only if nothing else
/// differs. Everything else compares by Unicode code point.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    // Digits are ASCII, so working on bytes keeps UTF-8 sequences intact and
    // byte order equals code point order.
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    let mut zeros = Ordering::Equal;
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (si, sj) = (i, j);
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let (ra, rb) = (&a[si..i], &b[sj..j]);
            let (ta, tb) = (trim_zeros(ra), trim_zeros(rb));
            // Longer number (without leading zeros) is larger; same length:
            // digit by digit.
            let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
            if ord != Ordering::Equal {
                return ord;
            }
            if zeros == Ordering::Equal {
                zeros = ra.len().cmp(&rb.len());
            }
        } else {
            let ord = a[i].cmp(&b[j]);
            if ord != Ordering::Equal {
                return ord;
            }
            i += 1;
            j += 1;
        }
    }
    // A prefix comes first ("file" < "file1").
    (a.len() - i).cmp(&(b.len() - j)).then(zeros)
}

fn trim_zeros(digits: &[u8]) -> &[u8] {
    let start = digits.iter().position(|&d| d != b'0').unwrap_or(digits.len());
    &digits[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(names: &[&str]) -> Vec<String> {
        let mut v: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        v.sort_by(|a, b| natural_cmp(a, b));
        v
    }

    #[test]
    fn natural_order() {
        assert_eq!(
            sorted(&["file10.txt", "file2.txt", "file1.txt", "file", "file02.txt", "file1a.txt"]),
            ["file", "file1.txt", "file1a.txt", "file2.txt", "file02.txt", "file10.txt"]
        );
        assert_eq!(sorted(&["v1.10", "v1.9", "v1.2.3", "v10"]), ["v1.2.3", "v1.9", "v1.10", "v10"]);
        assert_eq!(sorted(&["img 10.png", "img 9.png", "img 100.png"]), ["img 9.png", "img 10.png", "img 100.png"]);
        // Arbitrarily long numbers, no overflow.
        assert_eq!(
            natural_cmp("x123456789012345678901234567890", "x99999999999999999999"),
            Ordering::Greater
        );
        assert_eq!(natural_cmp("a0", "a00"), Ordering::Less);
        assert_eq!(natural_cmp("a000", "a"), Ordering::Greater);
        assert_eq!(natural_cmp("abc", "abc"), Ordering::Equal);
        // Non-ASCII text is compared by code point, digits inside still natural.
        assert_eq!(sorted(&["čaj 10", "čaj 2", "zebra"]), ["zebra", "čaj 2", "čaj 10"]);
    }

    #[test]
    fn extension_rule() {
        assert_eq!(split_ext("report.pdf", false), ("report", "pdf"));
        assert_eq!(split_ext("archive.tar.gz", false), ("archive.tar", "gz"));
        assert_eq!(split_ext(".gitignore", false), (".gitignore", ""));
        assert_eq!(split_ext("README", false), ("README", ""));
        assert_eq!(split_ext("odd.", false), ("odd.", ""));
        assert_eq!(split_ext("my.project", true), ("my.project", ""), "folders are not split");
        assert_eq!(split_ext("čaj.txt", false), ("čaj", "txt"));
        // Found by Find files, with their folder.
        assert_eq!(split_ext("src.d\\main", false), ("src.d\\main", ""), "a dot in the folder");
        assert_eq!(split_ext("src/a.rs", false), ("src/a", "rs"));
        assert_eq!(split_ext("conf\\.gitignore", false), ("conf\\.gitignore", ""));
    }

    #[test]
    fn sorts_by_any_column_by_its_type() {
        let mut l = Listing::new("/".into(), None, Sort::default(), false, cols());
        l.apply_items(vec![
            em("b.txt", false, 10, 300),
            em("a.zip", false, 2000, 100),
            em("c.dll", false, 5, 200),
            em("d.dll", false, 7, 400),
            em("folder", true, 0, 50),
        ]);
        l.apply_details(vec![
            DetailItem { name: "c.dll".into(), values: vec![("version".into(), Value::Text("10.0.2".into()))] },
            DetailItem { name: "d.dll".into(), values: vec![("version".into(), Value::Text("9.1".into()))] },
        ]);
        let order = |l: &mut Listing, s: Sort| {
            l.set_sort(s);
            l.refresh_view();
            names(l)
        };
        assert_eq!(order(&mut l, sort("size", false)), ["folder", "c.dll", "d.dll", "b.txt", "a.zip"]);
        assert_eq!(order(&mut l, sort("modified", true)), ["folder", "d.dll", "b.txt", "c.dll", "a.zip"]);
        assert_eq!(order(&mut l, sort("ext", false)), ["folder", "c.dll", "d.dll", "b.txt", "a.zip"]);
        // Versions compare naturally (9.1 < 10.0.2); items without a value first.
        assert_eq!(order(&mut l, sort("version", false)), ["folder", "a.zip", "b.txt", "d.dll", "c.dll"]);
        // Unknown column keys fall back to the name.
        assert_eq!(order(&mut l, sort("nope", false)), ["folder", "a.zip", "b.txt", "c.dll", "d.dll"]);
        assert_eq!(l.stats().bytes, 2022, "the size column is summed");
    }

    #[test]
    fn items_read_again_beside_it_are_taken_over_at_once() {
        let mut l = Listing::new("/".into(), None, Sort::default(), false, cols());
        l.apply_items(vec![e("a", false, 1), e("b", false, 2), e("c", false, 3)]);
        l.finish(None);
        l.refresh_view();
        let before = l.generation();
        assert!(!l.replace_items(vec![e("c", false, 3), e("a", false, 1), e("b", false, 2)]), "the same, in another order");
        assert_eq!(l.generation(), before);
        assert!(l.replace_items(vec![e("d", false, 4), e("c", false, 30), e("a", false, 1)]));
        assert_eq!(names(&l), ["a", "c", "d"]);
        assert!(l.row_by_name("b").is_none() && !l.is_dirty());
        assert_eq!(l.row_by_name("c").unwrap().entry, e("c", false, 30));
        assert_eq!(l.state, LoadState::Complete);
    }

    #[test]
    fn rows_gone_when_a_read_ends_leave_no_view_past_them() {
        let mut l = Listing::new("/".into(), None, Sort::default(), false, cols());
        l.apply_items(vec![e("a", false, 1), e("b", false, 1), e("c", false, 1)]);
        l.finish(None);
        l.refresh_view();
        // Read again: "a" is gone.
        let mut l = Listing::new("/".into(), Some(l.into_cached()), Sort::default(), false, cols());
        l.apply_items(vec![e("b", false, 1), e("c", false, 1)]);
        l.finish(None);
        assert_eq!(l.len(), 2);
        assert_eq!((0..3).map(|i| l.get(i).map(|r| r.entry.name.clone())).collect::<Vec<_>>(), [Some("b".into()), Some("c".into()), None]);
    }

    #[test]
    fn as_listed_keeps_the_order_of_the_last_read() {
        let mut l = Listing::new("/".into(), None, Sort::as_listed(), false, cols());
        l.apply_items(vec![e("b", true, 0), e("c", true, 0), e("a", true, 0)]);
        l.finish(None);
        l.refresh_view();
        assert_eq!(names(&l), ["b", "c", "a"]);
        l.set_sort(Sort::default());
        l.refresh_view();
        assert_eq!(names(&l), ["a", "b", "c"]);
        // Read again (from what it had) in another order: that order.
        let mut l = Listing::new("/".into(), Some(l.into_cached()), Sort::as_listed(), false, cols());
        l.apply_items(vec![e("a", true, 0), e("b", true, 0), e("c", true, 0)]);
        l.finish(None);
        l.refresh_view();
        assert_eq!(names(&l), ["a", "b", "c"]);
    }

    #[test]
    fn ties_are_by_name_ascending_in_both_directions() {
        let mut l = Listing::new("/".into(), None, Sort::default(), false, cols());
        l.apply_items(vec![
            e("b.txt", false, 5),
            e("a.txt", false, 5),
            e("a.dll", false, 5),
            e("big.bin", false, 9),
            e("Zeta", true, 0),
            e("alpha", true, 0),
        ]);
        let order = |l: &mut Listing, s: Sort| {
            l.set_sort(s);
            l.refresh_view();
            names(l)
        };
        assert_eq!(order(&mut l, sort("size", false)), ["alpha", "Zeta", "a.dll", "a.txt", "b.txt", "big.bin"]);
        assert_eq!(order(&mut l, sort("size", true)), ["alpha", "Zeta", "big.bin", "a.dll", "a.txt", "b.txt"]);
        assert_eq!(order(&mut l, sort("ext", true)), ["alpha", "Zeta", "a.txt", "b.txt", "a.dll", "big.bin"]);
        // Sorting by name itself does reverse.
        assert_eq!(order(&mut l, sort("name", true)), ["Zeta", "alpha", "big.bin", "b.txt", "a.txt", "a.dll"]);
    }

    #[test]
    fn natural_cmp_is_a_total_order() {
        let names = ["a", "a0", "a00", "a1", "a01", "a10", "a2", "b", "1", "01", "001", "10", "2", "x1y2", "x1y10", "x01y2", ""];
        for x in names {
            assert_eq!(natural_cmp(x, x), Ordering::Equal);
            for y in names {
                assert_eq!(natural_cmp(x, y), natural_cmp(y, x).reverse(), "{x} vs {y}");
                for z in names {
                    if natural_cmp(x, y) == Ordering::Less && natural_cmp(y, z) == Ordering::Less {
                        assert_eq!(natural_cmp(x, z), Ordering::Less, "{x} < {y} < {z}");
                    }
                }
            }
        }
    }

    #[test]
    fn details_resort_only_when_sorting_by_a_lazy_column() {
        let mut l = Listing::new("/".into(), None, Sort::default(), false, cols());
        l.apply_items(vec![e("a.dll", false, 1), e("b.dll", false, 1)]);
        l.refresh_view();
        let detail = |n: &str, v: &str| DetailItem { name: n.into(), values: vec![("version".into(), Value::Text(v.into()))] };
        l.apply_details(vec![detail("a.dll", "2.0")]);
        assert!(!l.is_dirty(), "sorted by name: lazy values don't change the order");
        assert_eq!(l.lazy_sort_column(), None);

        l.set_sort(sort("version", false));
        assert!(l.lazy_sort_column().is_some());
        l.refresh_view();
        l.apply_details(vec![detail("b.dll", "1.0")]);
        assert!(l.is_dirty(), "sorted by version: the view needs re-sorting");
        l.refresh_view();
        assert_eq!(names(&l), ["b.dll", "a.dll"]);
    }

    #[test]
    fn listing_uses_natural_order() {
        let mut l = Listing::new("/".into(), None, Sort::default(), false, cols());
        l.apply_items(vec![e("Track 10.mp3", false, 1), e("track 9.mp3", false, 1), e("Disc 2", true, 0), e("disc 10", true, 0)]);
        l.refresh_view();
        assert_eq!(names(&l), ["Disc 2", "disc 10", "track 9.mp3", "Track 10.mp3"]);
    }

    use xcmd_protocol::Kind;

    /// Like the local plugin: name, ext, version (lazy), size, modified.
    fn cols() -> Arc<Columns> {
        Arc::new(Columns::new(vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef::new("ext", "Ext", ColumnType::Ext),
            ColumnDef { lazy: true, ..ColumnDef::new("version", "Version", ColumnType::Version) },
            ColumnDef::new("size", "Size", ColumnType::Size),
            ColumnDef::new("modified", "Modified", ColumnType::DateTime),
        ]))
    }

    fn em(name: &str, dir: bool, size: u64, mtime: i64) -> Entry {
        Entry {
            name: name.into(),
            kind: if dir { Kind::Dir } else { Kind::File },
            hidden: name.starts_with('.'),
            link: false,
            values: vec![if dir { Value::Null } else { Value::Int(size as i64) }, Value::Int(mtime)],
        }
    }

    fn e(name: &str, dir: bool, size: u64) -> Entry {
        em(name, dir, size, 1)
    }

    fn sort(column: &str, descending: bool) -> Sort {
        Sort { column: column.into(), descending }
    }

    fn names(l: &Listing) -> Vec<String> {
        (0..l.len()).map(|i| l.get(i).unwrap().entry.name.clone()).collect()
    }

    #[test]
    fn merges_cache_with_fresh_items() {
        let mut first = Listing::new("/x".into(), None, Sort::default(), false, cols());
        first.apply_items(vec![e("b.txt", false, 1), e("A", true, 0), e("gone.txt", false, 1)]);
        first.finish(Some("/".into()));
        first.refresh_view();
        assert_eq!(names(&first), ["A", "b.txt", "gone.txt"]);

        let mut second = Listing::new("/x".into(), Some(first.into_cached()), Sort::default(), false, cols());
        assert_eq!(second.cached, Some(true));
        // Cached rows are visible immediately, but stale.
        assert_eq!(names(&second), ["A", "b.txt", "gone.txt"]);
        assert!(!second.get(0).unwrap().fresh);
        assert_eq!(second.parent.as_deref(), Some("/"));

        second.apply_items(vec![e("new.txt", false, 5), e("b.txt", false, 2)]);
        second.refresh_view();
        assert_eq!(names(&second), ["A", "b.txt", "gone.txt", "new.txt"]);
        assert!(second.get(1).unwrap().fresh);
        assert_eq!(second.get(1).unwrap().entry.value(0), &Value::Int(2));

        second.apply_items(vec![e("A", true, 0)]);
        second.finish(Some("/".into()));
        second.refresh_view();
        assert_eq!(names(&second), ["A", "b.txt", "new.txt"]);
        assert_eq!(second.state, LoadState::Complete);
    }

    #[test]
    fn kept_rows_are_shown_as_they_were() {
        let mut first = Listing::new("/x".into(), None, Sort::default(), false, cols());
        first.apply_items(vec![e("b.txt", false, 1), e("A", true, 0)]);
        let kept = Listing::kept("/x".into(), first.into_cached(), Sort::default(), false, cols());
        assert_eq!(names(&kept), ["A", "b.txt"]);
        assert_eq!((kept.state.clone(), kept.cached, kept.is_loading()), (LoadState::Complete, None, false), "nothing to read");
        assert!(kept.get(0).unwrap().fresh && kept.row_by_name("b.txt").is_some());
    }

    #[test]
    fn column_settings_reorder_columns_but_values_stay_with_them() {
        let declared = cols().defs.clone();
        let prefs = ColumnPrefs::parse("modified:150 name -size ext");
        let c = Arc::new(Columns::with_prefs(declared.clone(), &prefs));
        let keys: Vec<&str> = c.defs.iter().map(|d| d.key.as_str()).collect();
        assert_eq!(keys, ["modified", "name", "size", "ext", "version"]);
        assert_eq!(c.defs[0].width, Some(150.0));
        assert!(!c.defs[2].visible);
        let mut l = Listing::new("/".into(), None, sort("modified", true), false, cols());
        l.apply_items(vec![em("a", false, 10, 300), em("b", false, 20, 100)]);
        l.refresh_view();
        l.set_columns(c.clone());
        assert!(!l.is_dirty(), "the same rows in the same order");
        let a = l.row_by_name("a").unwrap();
        assert_eq!(l.columns().value(a, c.find("size").unwrap()), Some(&Value::Int(10)));
        assert_eq!(l.columns().value(a, c.find("modified").unwrap()), Some(&Value::Int(300)));
        assert_eq!(names(&l), ["a", "b"]);
        // Sorting by a hidden column still works.
        l.set_sort(sort("size", true));
        l.refresh_view();
        assert_eq!(names(&l), ["b", "a"]);
        // No settings: the plugin's own columns.
        assert_eq!(Columns::with_prefs(declared, &ColumnPrefs::default()).defs, cols().defs);
    }

    #[test]
    fn sorting_and_hidden() {
        let mut l = Listing::new("/".into(), None, Sort::default(), false, cols());
        l.apply_items(vec![e("z", false, 1), e(".h", false, 100), e("a", false, 3), e("dir", true, 0)]);
        l.refresh_view();
        assert_eq!(names(&l), ["dir", "a", "z"]);
        assert_eq!(l.stats(), Stats { dirs: 1, files: 2, bytes: 4, hidden: 1, filtered: 0 });

        l.set_show_hidden(true);
        l.set_sort(sort("size", true));
        assert!(l.is_dirty());
        l.refresh_view();
        assert_eq!(names(&l), ["dir", ".h", "a", "z"]);
        assert_eq!(l.position_of("a"), Some(2));
    }

    #[test]
    fn folder_sizes_show_in_the_size_column_and_sort() {
        let mut l = Listing::new("/".into(), None, sort("size", false), true, cols());
        l.apply_items(vec![e("big", true, 0), e("small", true, 0), e("unknown", true, 0), e("f.txt", false, 50)]);
        l.refresh_view();
        let size = l.columns().of_type(ColumnType::Size).unwrap();
        assert!(l.set_folder_size("big", FolderSize { bytes: Value::Int(900), files: 3, folders: 1, complete: true, cached: None }));
        assert!(l.set_folder_size("small", FolderSize { bytes: Value::Int(10), files: 1, folders: 0, complete: false, cached: None }));
        assert!(!l.set_folder_size("f.txt", FolderSize::pending()), "files have their own size");
        assert!(!l.set_folder_size("nope", FolderSize::pending()));
        l.refresh_view();
        assert_eq!(names(&l), ["unknown", "small", "big", "f.txt"], "folders by size (unknown first), files after");
        let big = l.row_by_name("big").unwrap();
        assert_eq!(l.columns().value(big, size), Some(&Value::Int(900)));
        // Read again: the sizes stay.
        l.apply_items(vec![e("big", true, 0), e("small", true, 0)]);
        l.refresh_view();
        assert_eq!(l.row_by_name("big").unwrap().folder_size.as_ref().map(|f| f.files), Some(3));
        // Now a file of that name: no folder size.
        l.apply_items(vec![e("big", false, 7)]);
        assert!(l.row_by_name("big").unwrap().folder_size.is_none());
        // Cached: only finished sizes.
        let cached = l.to_cached();
        let small = cached.rows.iter().find(|r| r.entry.name == "small").unwrap();
        assert!(small.folder_size.is_none(), "unfinished sizes are not cached");
    }

    #[test]
    fn cached_folder_sizes_and_what_a_folder_holds_directly() {
        use crate::size_cache::CachedSize;
        let mut l = Listing::new("/".into(), None, Sort::default(), true, cols());
        let link = Entry { link: true, ..e("link", true, 0) };
        l.apply_items(vec![e("a", true, 0), e("b", true, 0), link, e("f", false, 50), e("g", false, 7)]);
        l.refresh_view();
        let (direct, folders) = l.direct();
        assert_eq!(direct, crate::size_cache::Direct { bytes: 57, files: 3, folders: 2 }, "the link is a file of no bytes");
        assert_eq!(folders, ["a", "b"]);
        let at = std::time::SystemTime::UNIX_EPOCH;
        l.set_folder_size("b", FolderSize { bytes: Value::Int(1), files: 1, folders: 0, complete: true, cached: None });
        assert!(l.apply_cached_sizes(|name| (name != "f").then_some(CachedSize { bytes: 10, files: 1, folders: 0, at })));
        fn size(l: &Listing, n: &str) -> Option<FolderSize> {
            l.row_by_name(n).unwrap().folder_size.clone()
        }
        assert_eq!(size(&l, "a").map(|f| (f.bytes, f.cached)), Some((Value::Int(10), Some(at))));
        assert_eq!(size(&l, "b").map(|f| f.cached), Some(None), "its own size stays");
        assert!(size(&l, "link").is_none(), "links are not folders here");
        assert!(!l.retain_cached_sizes(|name| name == "a"));
        assert_eq!(l.forget_cached_sizes(), ["a"]);
        assert!(size(&l, "a").is_none() && size(&l, "b").is_some());
    }

    #[test]
    fn filter_shows_matching_items_and_counts_the_rest() {
        let mut l = Listing::new("/".into(), None, Sort::default(), false, cols());
        l.apply_items(vec![e("photos", true, 0), e("a.jpg", false, 10), e("b.png", false, 20), e("c.txt", false, 5), e(".x.jpg", false, 1)]);
        l.refresh_view();
        l.set_filter(NameFilter::parse("*.jpg;*.png"));
        assert!(l.is_dirty());
        l.refresh_view();
        assert_eq!(names(&l), ["a.jpg", "b.png"]);
        assert_eq!(l.stats(), Stats { dirs: 0, files: 2, bytes: 30, hidden: 1, filtered: 2 }, "hidden ones count as hidden");
        assert!(!l.filter_accepts(l.row_by_name("c.txt").unwrap()));
        // Items arriving later are filtered too.
        l.apply_items(vec![e("d.jpg", false, 1), e("e.doc", false, 1)]);
        l.refresh_view();
        assert_eq!(names(&l), ["a.jpg", "b.png", "d.jpg"]);
        l.set_filter(NameFilter::parse("*.jpg; ph"));
        l.refresh_view();
        assert_eq!(names(&l), ["photos", "a.jpg", "d.jpg"], "folders are filtered like files");
        l.set_filter(None);
        l.refresh_view();
        assert_eq!(l.len(), 6);
        assert_eq!(l.stats().filtered, 0);
        // The cache keeps every row, whatever the filter.
        l.set_filter(NameFilter::parse("zzz"));
        l.refresh_view();
        assert_eq!(l.len(), 0);
        assert_eq!(l.to_cached().rows.len(), 7);
    }

    #[test]
    fn rows_can_be_removed_and_added_by_operations() {
        let mut l = Listing::new("/".into(), None, Sort::default(), false, cols());
        l.apply_items(vec![e("a.txt", false, 1), e("b.txt", false, 1)]);
        l.finish(None);
        l.refresh_view();
        // A rename: the old row goes, the plugin's entry for the new name comes.
        assert_eq!(l.remove_rows(&["a.txt", "nope"]), 1);
        l.apply_items(vec![e("z.txt", false, 1)]);
        assert!(l.is_dirty());
        l.refresh_view();
        assert_eq!(names(&l), ["b.txt", "z.txt"]);
        assert_eq!(l.position_of("z.txt"), Some(1));
        assert_eq!(l.remove_rows(&["missing"]), 0);
        assert!(!l.is_dirty());
        // Removing without adding (a deletion): every view position is valid at once.
        assert_eq!(l.remove_rows(&["z.txt"]), 1);
        assert_eq!(l.len(), 1);
        assert_eq!(names(&l), ["b.txt"]);
        assert!(l.get(1).is_none());
    }

    #[test]
    fn details_are_dropped_when_file_changes() {
        let mut l = Listing::new("/".into(), None, Sort::default(), false, cols());
        l.apply_items(vec![e("a.dll", false, 1)]);
        let v10 = Value::Text("1.0".into());
        l.apply_details(vec![DetailItem { name: "a.dll".into(), values: vec![("version".into(), v10.clone())] }]);
        assert_eq!(l.row_by_name("a.dll").unwrap().detail("version"), Some(&v10));
        l.apply_items(vec![e("a.dll", false, 1)]);
        assert_eq!(l.row_by_name("a.dll").unwrap().detail("version"), Some(&v10));
        l.apply_items(vec![e("a.dll", false, 2)]);
        assert_eq!(l.row_by_name("a.dll").unwrap().detail("version"), None);
    }
}
