//! Compare mode (Shift+F2): the folders of the two panels side by side, as
//! a diff. The left one is *before*, the right one *after*: an item only
//! on the left was deleted, one only on the right is new, and one on both
//! sides changed if its size or modification time differs.
//!
//! [`compare`] pairs the rows the two [`Listing`]s show (their views, so
//! hidden files and the filter apply as usual) and sorts the pairs as one
//! list. Both panels then draw that list, each its own side of every pair,
//! with a blank row where it has no item.

use std::collections::HashMap;

use unicode_normalization::UnicodeNormalization;
use xcmd_protocol::{ColumnType, Value};

use crate::listing::{Columns, CrossSort, Listing, LoadState, Row, Sort};

/// Modification times this close count as the same: FAT and exFAT keep
/// them in 2-second steps.
pub const TIME_TOLERANCE: i64 = 2;
const HOUR: i64 = 3600;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    /// 0 for the left panel, 1 for the right one.
    pub fn index(self) -> usize {
        match self {
            Side::Left => 0,
            Side::Right => 1,
        }
    }

    pub fn of(index: usize) -> Side {
        if index == 0 { Side::Left } else { Side::Right }
    }

    pub fn other(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// On both sides, and not different by size or time.
    Same,
    /// Only on the left: deleted.
    Deleted,
    /// Only on the right: new.
    New,
    /// On both sides, with a different size or time.
    Changed,
    /// Its name stands for two items on one side once case is ignored
    /// (`Readme.md` and `README.md` against a side that ignores case), so
    /// it is not paired with anything.
    Collision,
    /// On one side only, but the other side could not be read: whether it
    /// is new or deleted is not known.
    Unknown,
}

impl State {
    /// The marker in the row's gutter (also what screen readers are told).
    pub fn marker(self) -> &'static str {
        match self {
            State::Same | State::Unknown => "",
            State::Deleted => "−",
            State::New => "+",
            State::Changed => "~",
            State::Collision => "!",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            State::Same => "same",
            State::Deleted => "deleted",
            State::New => "new",
            State::Changed => "changed",
            State::Collision => "name collision",
            State::Unknown => "not compared",
        }
    }
}

/// What comparing a pair's contents found (Space, Alt+Shift+Enter in
/// compare mode; see `compare_content`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Content {
    /// Not compared.
    #[default]
    Unknown,
    /// Being compared.
    Comparing,
    Same,
    /// How many items differ (1 for files).
    Differ(u64),
    /// Could not be compared, and why.
    Failed(String),
}

impl Content {
    /// Its marker in the row's gutter.
    pub fn marker(&self) -> &'static str {
        match self {
            Content::Unknown => "",
            Content::Comparing => "…",
            Content::Same => "≡",
            Content::Differ(_) => "≠",
            Content::Failed(_) => "?",
        }
    }

    /// What screen readers are told (None: nothing).
    pub fn describe(&self, is_dir: bool) -> Option<String> {
        Some(match self {
            Content::Unknown => return None,
            Content::Comparing => "comparing contents".to_owned(),
            Content::Same => "contents identical".to_owned(),
            Content::Differ(n) if is_dir => format!("contents differ: {n} {}", if *n == 1 { "item" } else { "items" }),
            Content::Differ(_) => "contents differ".to_owned(),
            Content::Failed(why) => format!("contents not compared: {why}"),
        })
    }
}

/// One row of compare mode: an item of the left folder, of the right one,
/// or the same item in both.
#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    /// View positions in the left and right listings.
    pub left: Option<usize>,
    pub right: Option<usize>,
    /// The item's name (the left one's, if on both sides).
    pub name: String,
    pub is_dir: bool,
    pub state: State,
    /// Which cells differ (on both sides only).
    pub size_differs: bool,
    pub time_differs: bool,
    /// The side with the later modification time, when times differ.
    pub newer: Option<Side>,
    /// On one side only while a side is still being read: it may yet turn
    /// up on the other side.
    pub provisional: bool,
    /// What comparing its contents found (on both sides only).
    pub content: Content,
}

impl Pair {
    pub fn on(&self, side: Side) -> Option<usize> {
        match side {
            Side::Left => self.left,
            Side::Right => self.right,
        }
    }

    /// Shown as a difference (not same, and not undecided).
    pub fn differs(&self) -> bool {
        !matches!(self.state, State::Same | State::Unknown)
    }
}

/// How many pairs are in each state (provisional ones not counted).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub same: usize,
    pub deleted: usize,
    pub new: usize,
    pub changed: usize,
    pub collisions: usize,
    /// One-sided while a side is still being read.
    pub provisional: usize,
}

impl Counts {
    pub fn differences(&self) -> usize {
        self.deleted + self.new + self.changed + self.collisions
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Both sides tell `a.txt` from `A.TXT` (both plugins' names are
    /// case-sensitive): names are compared as they are.
    pub case_sensitive: bool,
    /// Times exactly an hour apart count as the same (FAT drives keep local
    /// time, so daylight saving time moves them).
    pub ignore_hour: bool,
    /// Pairs that are the same are not listed.
    pub only_differences: bool,
    /// Per side (left, right): its plugin can't keep a file's time, so a
    /// copy has the time it was made (S3). A newer file of the same size
    /// there counts as the same: it is most likely the copy.
    pub loses_times: [bool; 2],
}

/// The pairs, sorted, as both panels list them.
#[derive(Clone, Debug, Default)]
pub struct Pairs {
    pub items: Vec<Pair>,
    /// Per side: the pair each view position is in (None: not listed, as
    /// with only differences).
    rows: [Vec<Option<usize>>; 2],
    pub counts: Counts,
    /// The listings' generations the pairs were made from.
    pub generations: [u64; 2],
}

impl Pairs {
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn get(&self, i: usize) -> Option<&Pair> {
        self.items.get(i)
    }

    /// The pair the row at view position `pos` of `side` is in.
    pub fn pair_of(&self, side: Side, pos: usize) -> Option<usize> {
        self.rows[side.index()].get(pos).copied().flatten()
    }

    /// The pair of the item called `name` (a folder or not), on either side.
    pub fn find(&self, name: &str, is_dir: bool) -> Option<usize> {
        self.items.iter().position(|p| p.name == name && p.is_dir == is_dir)
    }

    /// Made from these listings as they are now?
    pub fn current(&self, left: &Listing, right: &Listing) -> bool {
        self.generations == [left.generation(), right.generation()]
    }
}

/// What a name is compared by: composed (NFC, as macOS may keep names
/// decomposed), and lower-cased unless both sides are case-sensitive.
pub fn name_key(name: &str, case_sensitive: bool) -> String {
    let composed: String = name.nfc().collect();
    if case_sensitive { composed } else { composed.to_lowercase() }
}

/// How one side stands: read, still being read, or not readable.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Readable {
    Yes,
    Loading,
    No,
}

fn readable(l: &Listing) -> Readable {
    match l.state {
        // Not there: read, and empty.
        LoadState::Failed(_) if l.missing => Readable::Yes,
        LoadState::Failed(_) => Readable::No,
        LoadState::Loading => Readable::Loading,
        // A cancelled read is incomplete: what it lacks must not look deleted.
        LoadState::Cancelled => Readable::No,
        LoadState::Complete => Readable::Yes,
    }
}

/// Pairs the items the two listings show, and sorts them by `sort`.
pub fn compare(left: &Listing, right: &Listing, sort: &Sort, opts: &Options) -> Pairs {
    compare_with(left, right, sort, opts, &|_, _| Content::Unknown)
}

/// As [`compare`], with what is known of the contents of the items on both
/// sides (`content`, by their view positions): the same contents make a
/// pair the same even if its times differ, and different contents make it
/// changed even if size and time are the same.
pub fn compare_with(left: &Listing, right: &Listing, sort: &Sort, opts: &Options, content: &dyn Fn(usize, usize) -> Content) -> Pairs {
    let sides = [left, right];
    let state = [readable(left), readable(right)];
    // Per side: each view position with its key; keys that stand for
    // more than one item there are collisions.
    let keys: [Vec<(bool, String)>; 2] = sides.map(|l| {
        (0..l.len()).filter_map(|i| l.get(i)).map(|r| (r.entry.is_dir(), name_key(&r.entry.name, opts.case_sensitive))).collect()
    });
    let mut index: [HashMap<&(bool, String), Vec<usize>>; 2] = [HashMap::new(), HashMap::new()];
    for s in 0..2 {
        for (pos, k) in keys[s].iter().enumerate() {
            index[s].entry(k).or_default().push(pos);
        }
    }

    let mut items = Vec::with_capacity(keys[0].len().max(keys[1].len()));
    let one_sided = |side: Side, pos: usize, collision: bool| {
        let row = sides[side.index()].get(pos).expect("view position");
        let other = state[side.other().index()];
        let (state_, provisional) = if collision {
            (State::Collision, false)
        } else if other == Readable::No {
            (State::Unknown, false)
        } else {
            let s = if side == Side::Left { State::Deleted } else { State::New };
            // Either side may still change while it is read.
            (s, other == Readable::Loading || state[side.index()] == Readable::Loading)
        };
        Pair {
            left: (side == Side::Left).then_some(pos),
            right: (side == Side::Right).then_some(pos),
            name: row.entry.name.clone(),
            is_dir: row.entry.is_dir(),
            state: state_,
            size_differs: false,
            time_differs: false,
            newer: None,
            provisional,
            content: Content::Unknown,
        }
    };
    for (pos, k) in keys[0].iter().enumerate() {
        let here = &index[0][k];
        let there = index[1].get(k);
        let collision = here.len() > 1 || there.is_some_and(|t| t.len() > 1);
        match there {
            Some(t) if !collision => {
                let (l, r) = (left.get(pos).expect("view position"), right.get(t[0]).expect("view position"));
                let mut pair = paired(pos, l, left.columns(), t[0], r, right.columns(), opts);
                pair.content = content(pos, t[0]);
                match pair.content {
                    Content::Same if !pair.size_differs => pair.state = State::Same,
                    Content::Differ(_) => pair.state = State::Changed,
                    _ => {}
                }
                items.push(pair);
            }
            _ => items.push(one_sided(Side::Left, pos, collision)),
        }
    }
    for (pos, k) in keys[1].iter().enumerate() {
        let here = &index[1][k];
        match index[0].get(k) {
            // Paired above.
            Some(t) if here.len() == 1 && t.len() == 1 => {}
            Some(_) => items.push(one_sided(Side::Right, pos, true)),
            None => items.push(one_sided(Side::Right, pos, here.len() > 1)),
        }
    }

    let mut counts = Counts::default();
    for p in &items {
        match p.state {
            _ if p.provisional => counts.provisional += 1,
            State::Same => counts.same += 1,
            State::Deleted => counts.deleted += 1,
            State::New => counts.new += 1,
            State::Changed => counts.changed += 1,
            State::Collision => counts.collisions += 1,
            State::Unknown => {}
        }
    }
    if opts.only_differences {
        items.retain(|p| p.state != State::Same);
    }

    // Each pair sorts by its left item, or its right one if it has none.
    let by = CrossSort::new(sort, left.columns(), right.columns());
    let rep = |p: &Pair| -> (&Row, &Columns) {
        match p.left {
            Some(i) => (left.get(i).expect("view position"), left.columns()),
            None => (right.get(p.right.expect("a pair has a side")).expect("view position"), right.columns()),
        }
    };
    items.sort_by(|a, b| {
        let ((ra, ca), (rb, cb)) = (rep(a), rep(b));
        by.cmp(ra, ca, rb, cb).then_with(|| a.right.is_some().cmp(&b.right.is_some()))
    });

    let mut rows = [vec![None; left.len()], vec![None; right.len()]];
    for (i, p) in items.iter().enumerate() {
        if let Some(l) = p.left {
            rows[0][l] = Some(i);
        }
        if let Some(r) = p.right {
            rows[1][r] = Some(i);
        }
    }
    Pairs { items, rows, counts, generations: [left.generation(), right.generation()] }
}

/// The side with the later time, if a file's times (`[left, right]`)
/// differ, by the rules of compare mode ([`Options`]).
pub fn newer(sizes: [Option<i64>; 2], times: [Option<i64>; 2], opts: &Options) -> Option<Side> {
    let [Some(a), Some(b)] = times else { return None };
    let d = (a - b).abs();
    if d <= TIME_TOLERANCE || (opts.ignore_hour && (d - HOUR).abs() <= TIME_TOLERANCE) {
        return None;
    }
    let newer = if a > b { Side::Left } else { Side::Right };
    let copied = opts.loses_times[newer.index()] && sizes[0].is_some() && sizes[0] == sizes[1];
    (!copied).then_some(newer)
}

/// An item on both sides: which of its cells differ.
fn paired(lp: usize, l: &Row, lc: &Columns, rp: usize, r: &Row, rc: &Columns, opts: &Options) -> Pair {
    let is_dir = l.entry.is_dir();
    // A folder's size is known only once added up (Space); its time
    // changes with whatever happens in it, so it is not compared. A cached
    // size is compared only with another cached one (a stale size against
    // a fresh one would mislead).
    let size_differs = match (size_of(l, lc), size_of(r, rc)) {
        (Some((a, ca)), Some((b, cb))) => ca == cb && a != b,
        _ => false,
    };
    let sizes = [size_of(l, lc), size_of(r, rc)].map(|size| size.map(|(size, _)| size));
    let newer = if is_dir { None } else { newer(sizes, [time_of(l, lc), time_of(r, rc)], opts) };
    let time_differs = newer.is_some();
    Pair {
        left: Some(lp),
        right: Some(rp),
        name: l.entry.name.clone(),
        is_dir,
        state: if size_differs || time_differs { State::Changed } else { State::Same },
        size_differs,
        time_differs,
        newer,
        provisional: false,
        content: Content::Unknown,
    }
}

/// The column compared as the size: the first one of type Size.
pub fn size_column(columns: &Columns) -> Option<usize> {
    columns.of_type(ColumnType::Size)
}

/// The column compared as the modification time: `modified`, if it is a
/// date, else the first date column.
pub fn time_column(columns: &Columns) -> Option<usize> {
    columns.find("modified").filter(|&c| columns.defs[c].kind == ColumnType::DateTime).or_else(|| columns.of_type(ColumnType::DateTime))
}

/// The size, and whether it is from the folder size cache.
fn size_of(row: &Row, columns: &Columns) -> Option<(i64, bool)> {
    if row.entry.is_dir() && !row.folder_size.as_ref().is_some_and(|f| f.complete) {
        return None;
    }
    let cached = row.folder_size.as_ref().is_some_and(|f| f.cached.is_some());
    columns.value(row, size_column(columns)?).and_then(Value::as_i64).map(|v| (v, cached))
}

fn time_of(row: &Row, columns: &Columns) -> Option<i64> {
    columns.value(row, time_column(columns)?).and_then(Value::as_i64)
}

/// The path `rel` (folder names below the compared folder) leads to from
/// `root`, with separator `sep`. `local`: paths of this computer, where
/// `""` is the drive list (a remote plugin's `""` is its empty root, whose
/// items are `/name`).
pub fn below(root: &str, rel: &[String], sep: &str, local: bool) -> String {
    let mut path = root.to_owned();
    for name in rel {
        path = if path.is_empty() && !local { format!("{sep}{name}") } else { crate::path::join(&path, name, sep) };
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listing::FolderSize;
    use std::sync::Arc;
    use xcmd_protocol::{ColumnDef, Entry, Kind};

    fn cols() -> Arc<Columns> {
        Arc::new(Columns::new(vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef::new("ext", "Ext", ColumnType::Ext),
            ColumnDef::new("size", "Size", ColumnType::Size),
            ColumnDef::new("modified", "Modified", ColumnType::DateTime),
        ]))
    }

    /// Like S3: a different column order, and the time under another key.
    fn other_cols() -> Arc<Columns> {
        Arc::new(Columns::new(vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef::new("changed", "Last modified", ColumnType::DateTime),
            ColumnDef::new("bytes", "Size", ColumnType::Size),
        ]))
    }

    fn file(name: &str, size: i64, mtime: i64) -> Entry {
        Entry { name: name.into(), kind: Kind::File, hidden: false, link: false, values: vec![Value::Int(size), Value::Int(mtime)] }
    }

    fn dir(name: &str) -> Entry {
        Entry { name: name.into(), kind: Kind::Dir, hidden: false, link: false, values: vec![Value::Null, Value::Int(5)] }
    }

    fn listing(items: Vec<Entry>) -> Listing {
        listing_with(items, cols())
    }

    fn listing_with(items: Vec<Entry>, columns: Arc<Columns>) -> Listing {
        let mut l = Listing::new("/x".into(), None, Sort::default(), false, columns);
        l.apply_items(items);
        l.finish(None);
        l.refresh_view();
        l
    }

    fn run(left: &Listing, right: &Listing, opts: Options) -> Pairs {
        compare(left, right, &Sort::default(), &opts)
    }

    fn sensitive() -> Options {
        Options { case_sensitive: true, ..Options::default() }
    }

    /// Each pair as "marker name" with the cells that differ.
    fn shown(p: &Pairs) -> Vec<String> {
        p.items
            .iter()
            .map(|p| {
                let mut s = format!("{}{}", if p.state == State::Same { "=" } else { p.state.marker() }, p.name);
                if p.size_differs {
                    s.push_str(" size");
                }
                if p.time_differs {
                    s.push_str(match p.newer {
                        Some(Side::Left) => " time<",
                        _ => " time>",
                    });
                }
                if p.provisional {
                    s.push_str(" ?");
                }
                s
            })
            .collect()
    }

    #[test]
    fn pairs_items_and_finds_what_differs() {
        let left = listing(vec![dir("src"), file("a.txt", 10, 100), file("b.txt", 10, 100), file("gone.txt", 1, 1), file("old.txt", 5, 900)]);
        let right = listing(vec![dir("src"), dir("docs"), file("a.txt", 10, 100), file("b.txt", 12, 100), file("new.txt", 1, 1), file("old.txt", 5, 100)]);
        let p = run(&left, &right, sensitive());
        assert_eq!(shown(&p), ["+docs", "=src", "=a.txt", "~b.txt size", "−gone.txt", "+new.txt", "~old.txt time<"]);
        assert_eq!(p.counts, Counts { same: 2, deleted: 1, new: 2, changed: 2, collisions: 0, provisional: 0 });
        // Every row of each side is in exactly one pair, at its place.
        for (side, l) in [(Side::Left, &left), (Side::Right, &right)] {
            for pos in 0..l.len() {
                let i = p.pair_of(side, pos).unwrap();
                assert_eq!(p.items[i].on(side), Some(pos));
            }
        }
        assert_eq!(p.find("b.txt", false), Some(3));
        assert!(p.current(&left, &right));
    }

    #[test]
    fn times_within_two_seconds_are_the_same_and_an_hour_can_be_ignored() {
        let left = listing(vec![file("fat.bin", 1, 1000), file("dst.bin", 1, 5000), file("far.bin", 1, 0)]);
        let right = listing(vec![file("fat.bin", 1, 1002), file("dst.bin", 1, 5000 + 3601), file("far.bin", 1, 3)]);
        assert_eq!(shown(&run(&left, &right, sensitive())), ["~dst.bin time>", "~far.bin time>", "=fat.bin"]);
        let hour = Options { ignore_hour: true, ..sensitive() };
        assert_eq!(shown(&run(&left, &right, hour)), ["=dst.bin", "~far.bin time>", "=fat.bin"]);
    }

    #[test]
    fn a_newer_copy_is_the_same_where_times_are_lost() {
        let left = listing(vec![file("copy", 5, 100), file("edited", 5, 900), file("grown", 6, 100), file("kept", 5, 100)]);
        let right = listing_with(vec![rfile("copy", 5, 800), rfile("edited", 5, 800), rfile("grown", 5, 800), rfile("kept", 5, 100)], other_cols());
        assert_eq!(shown(&run(&left, &right, sensitive())), ["~copy time>", "~edited time<", "~grown size time>", "=kept"]);
        // Only a newer one of the same size, and only on that side.
        let lost = Options { loses_times: [false, true], ..sensitive() };
        assert_eq!(shown(&run(&left, &right, lost)), ["=copy", "~edited time<", "~grown size time>", "=kept"]);
        let other = Options { loses_times: [true, false], ..sensitive() };
        assert_eq!(shown(&run(&left, &right, other)), ["~copy time>", "=edited", "~grown size time>", "=kept"]);
        // An unknown size says nothing.
        let mut unsized_ = rfile("copy", 5, 800);
        unsized_.values[1] = Value::Null;
        let right = listing_with(vec![unsized_], other_cols());
        let left = listing(vec![file("copy", 5, 100)]);
        assert_eq!(shown(&run(&left, &right, lost)), ["~copy time>"]);
    }

    #[test]
    fn case_and_composed_forms() {
        let decomposed = "Cafe\u{301}.txt"; // as macOS may keep it
        let left = listing(vec![file("Readme.md", 1, 1), file("Café.txt", 1, 1)]);
        let right = listing(vec![file("README.md", 1, 1), file(decomposed, 1, 1)]);
        // Ignoring case: the same items.
        assert_eq!(shown(&run(&left, &right, Options::default())), ["=Café.txt", "=Readme.md"]);
        // Case-sensitive: other items, but é is é however it is written.
        assert_eq!(shown(&run(&left, &right, sensitive())), ["=Café.txt", "+README.md", "−Readme.md"]);
    }

    #[test]
    fn names_that_collide_once_case_is_ignored_are_not_paired() {
        let left = listing(vec![file("Readme.md", 1, 1), file("README.md", 2, 1), file("x", 1, 1)]);
        let right = listing(vec![file("readme.md", 1, 1), file("x", 1, 1)]);
        let p = run(&left, &right, Options::default());
        assert_eq!(shown(&p), ["!README.md", "!Readme.md", "!readme.md", "=x"]);
        assert_eq!(p.counts.collisions, 3);
    }

    #[test]
    fn a_file_and_a_folder_of_the_same_name_are_two_items() {
        let left = listing(vec![file("build", 1, 1)]);
        let right = listing(vec![dir("build")]);
        assert_eq!(shown(&run(&left, &right, sensitive())), ["+build", "−build"]);
    }

    #[test]
    fn folders_compare_by_added_up_size_only() {
        let mut left = listing(vec![dir("a"), dir("b"), dir("c"), dir("d"), dir("e")]);
        let mut right = listing(vec![dir("a"), dir("b"), dir("c"), dir("d"), dir("e")]);
        // Times differ (5 vs 9) but folders' times are not compared.
        right.apply_items(vec![Entry { values: vec![Value::Null, Value::Int(9)], ..dir("a") }]);
        let size = |b: i64, complete: bool| FolderSize { bytes: Value::Int(b), files: 1, folders: 0, complete, cached: None };
        let cached = |b: i64| FolderSize { cached: Some(std::time::SystemTime::UNIX_EPOCH), ..size(b, true) };
        left.set_folder_size("b", size(10, true));
        right.set_folder_size("b", size(20, true));
        left.set_folder_size("c", size(10, true));
        right.set_folder_size("c", size(20, false)); // still being added up
        left.set_folder_size("d", cached(10));
        right.set_folder_size("d", size(20, true)); // cached against fresh
        left.set_folder_size("e", cached(10));
        right.set_folder_size("e", cached(20));
        left.refresh_view();
        right.refresh_view();
        assert_eq!(shown(&run(&left, &right, sensitive())), ["=a", "~b size", "=c", "=d", "~e size"]);
    }

    #[test]
    fn one_sided_items_are_provisional_while_a_side_is_read() {
        let left = listing(vec![file("a", 1, 1), file("b", 1, 1)]);
        let mut right = Listing::new("/y".into(), None, Sort::default(), false, cols());
        right.apply_items(vec![file("a", 1, 1)]);
        right.refresh_view();
        let p = run(&left, &right, sensitive());
        assert_eq!(shown(&p), ["=a", "−b ?"]);
        assert_eq!((p.counts.deleted, p.counts.provisional), (0, 1));
        right.finish(None);
        right.refresh_view();
        assert!(!p.current(&left, &right), "the right side changed");
        assert_eq!(shown(&run(&left, &right, sensitive())), ["=a", "−b"]);
    }

    #[test]
    fn a_side_that_cannot_be_read_hides_nothing_as_deleted() {
        let left = listing(vec![file("a", 1, 1), file("b", 1, 1)]);
        let mut right = listing(vec![file("a", 1, 1)]);
        right.fail("Access denied".into());
        right.refresh_view();
        let p = run(&left, &right, sensitive());
        assert_eq!(p.items[1].state, State::Unknown);
        assert_eq!(p.counts.differences(), 0);
        // Not there at all: everything on the left was deleted.
        let mut missing = Listing::new("/y".into(), None, Sort::default(), false, cols());
        missing.clear_rows();
        missing.fail("No such folder".into());
        missing.missing = true;
        missing.refresh_view();
        assert_eq!(shown(&run(&left, &missing, sensitive())), ["−a", "−b"]);
        assert_eq!(shown(&run(&missing, &left, sensitive())), ["+a", "+b"]);
    }

    #[test]
    fn only_differences_leaves_out_what_is_the_same() {
        let left = listing(vec![file("a", 1, 1), file("b", 1, 1), file("c", 1, 1)]);
        let right = listing(vec![file("a", 1, 1), file("b", 2, 1)]);
        let p = run(&left, &right, Options { only_differences: true, ..sensitive() });
        assert_eq!(shown(&p), ["~b size", "−c"]);
        assert_eq!(p.counts.same, 1, "counted all the same");
        assert_eq!(p.pair_of(Side::Left, 0), None, "a is not listed");
        assert_eq!(p.pair_of(Side::Left, 1), Some(0));
    }

    /// An item of a listing with `other_cols` (time first, then size).
    fn rfile(name: &str, size: i64, mtime: i64) -> Entry {
        Entry { values: vec![Value::Int(mtime), Value::Int(size)], ..file(name, 0, 0) }
    }

    #[test]
    fn sorted_as_one_list_with_each_side_by_its_own_columns() {
        let left = listing(vec![file("big", 900, 1), file("small", 1, 1)]);
        let right = listing_with(vec![rfile("mid", 50, 70), rfile("tiny", 0, 60), rfile("big", 900, 1)], other_cols());
        let names = |p: &Pairs| p.items.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
        let by_size = Sort { column: "size".into(), descending: true };
        let p = compare(&left, &right, &by_size, &sensitive());
        assert_eq!(names(&p), ["big", "mid", "small", "tiny"], "the right side's size is its `bytes` column");
        assert_eq!(p.items[0].state, State::Same, "size and time found by type on each side");
        // A column only the right side has: the left's items have no value
        // (first), then by name.
        let by_changed = Sort { column: "changed".into(), descending: false };
        assert_eq!(names(&compare(&left, &right, &by_changed, &sensitive())), ["big", "small", "tiny", "mid"]);
    }

    #[test]
    fn what_is_known_of_contents_decides_same_and_changed() {
        let left = listing(vec![file("copied", 5, 100), file("edited", 5, 100), file("grew", 5, 100), file("other", 5, 100)]);
        let right = listing(vec![file("copied", 5, 900), file("edited", 5, 100), file("grew", 6, 100), file("other", 5, 900)]);
        let names = |l: &Listing, pos: usize| l.get(pos).unwrap().entry.name.clone();
        let p = compare_with(&left, &right, &Sort::default(), &sensitive(), &|l, _| match names(&left, l).as_str() {
            "copied" => Content::Same,
            "edited" => Content::Differ(1),
            "grew" => Content::Comparing,
            _ => Content::Unknown,
        });
        // Copied: times differ but the bytes are the same; edited: same size
        // and time, other bytes.
        assert_eq!(shown(&p), ["=copied time>", "~edited", "~grew size", "~other time>"]);
        assert_eq!(p.items[0].content, Content::Same);
        assert_eq!(p.counts.same, 1);
        assert_eq!(p.counts.changed, 3);
        assert_eq!(Content::Differ(3).describe(true).as_deref(), Some("contents differ: 3 items"));
    }

    #[test]
    fn time_and_size_columns_are_found_by_type() {
        let c = other_cols();
        assert_eq!(size_column(&c), Some(2));
        assert_eq!(time_column(&c), Some(1));
        assert_eq!(time_column(&cols()), Some(3));
    }

    #[test]
    fn paths_below_the_compared_folder() {
        assert_eq!(below("C:\\a", &["b".into(), "c".into()], "\\", true), "C:\\a\\b\\c");
        assert_eq!(below("/", &["x".into()], "/", true), "/x");
        assert_eq!(below("/r", &[], "/", false), "/r");
        assert_eq!(below("", &["bucket".into(), "k".into()], "/", false), "/bucket/k");
    }
}
