//! Multi-rename (Ctrl+M): new names for many items of one folder, from a
//! pattern, checked before anything is renamed.
//!
//! * [`template`] — the name and extension templates (`[N]_[C:3]`).
//! * [`preview`] — the new name of every item, and what is wrong with it:
//!   a name the plugin doesn't accept, two items with the same new name, a
//!   new name already taken by an item not renamed.
//! * [`plan`] — the renames one after another, in an order that never
//!   needs to replace an item (cycles go through a temporary name).
//! * [`log`] — the batches done, written as they run, to undo them (also
//!   after a crash).

pub mod date;
pub mod log;
pub mod plan;
pub mod template;

use std::collections::HashMap;

use regex::{NoExpand, Regex, RegexBuilder};
use xcmd_protocol::{ColumnDef, ColumnType, NameRules, Value};

pub use crate::listing::split_ext;
pub use plan::Step;
pub use template::{Counter, Template, TemplateError};

/// Letter case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Case {
    #[default]
    Unchanged,
    Lower,
    Upper,
    /// The first letter upper case, the rest lower case.
    First,
    /// The first letter of each word upper case, the rest lower case.
    Title,
}

impl Case {
    pub const ALL: [Case; 5] = [Case::Unchanged, Case::Lower, Case::Upper, Case::First, Case::Title];

    pub fn label(self) -> &'static str {
        match self {
            Case::Unchanged => "Unchanged",
            Case::Lower => "lower case",
            Case::Upper => "UPPER CASE",
            Case::First => "First letter",
            Case::Title => "Title Case",
        }
    }

    /// For the settings.
    pub fn key(self) -> &'static str {
        match self {
            Case::Unchanged => "unchanged",
            Case::Lower => "lower",
            Case::Upper => "upper",
            Case::First => "first",
            Case::Title => "title",
        }
    }

    pub fn from_key(s: &str) -> Case {
        Case::ALL.into_iter().find(|c| c.key() == s).unwrap_or_default()
    }
}

/// What the Case setting changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaseOf {
    #[default]
    Name,
    Ext,
    Both,
}

impl CaseOf {
    pub const ALL: [CaseOf; 3] = [CaseOf::Name, CaseOf::Ext, CaseOf::Both];

    pub fn label(self) -> &'static str {
        match self {
            CaseOf::Name => "of the name",
            CaseOf::Ext => "of the extension",
            CaseOf::Both => "of both",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            CaseOf::Name => "name",
            CaseOf::Ext => "ext",
            CaseOf::Both => "both",
        }
    }

    pub fn from_key(s: &str) -> CaseOf {
        CaseOf::ALL.into_iter().find(|c| c.key() == s).unwrap_or_default()
    }
}

/// `text` in case `case`. `word_before`: the text it follows ends in a
/// letter or digit (so Title Case doesn't start a word there).
pub fn apply_case(text: &str, case: Case, word_before: bool) -> String {
    match case {
        Case::Unchanged => text.to_owned(),
        Case::Lower => text.to_lowercase(),
        Case::Upper => text.to_uppercase(),
        Case::First => {
            let mut c = text.chars();
            match c.next() {
                Some(f) if !word_before => f.to_uppercase().chain(c.as_str().to_lowercase().chars()).collect(),
                _ => text.to_lowercase(),
            }
        }
        Case::Title => {
            let mut out = String::with_capacity(text.len());
            let mut in_word = word_before;
            for c in text.chars() {
                if in_word {
                    out.extend(c.to_lowercase());
                } else {
                    out.extend(c.to_uppercase());
                }
                // An apostrophe stays inside a word (Don't, O'Neil → O'neil).
                in_word = c.is_alphanumeric() || (in_word && c == '\'');
            }
            out
        }
    }
}

/// Everything filled in in the dialog (and saved as a preset).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub name: String,
    pub ext: String,
    pub find: String,
    pub replace: String,
    pub regex: bool,
    pub match_case: bool,
    /// Find and replace in the extension too (else in the name only).
    pub ext_too: bool,
    pub case: Case,
    pub case_of: CaseOf,
    pub counter: Counter,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            name: "[N]".into(),
            ext: "[E]".into(),
            find: String::new(),
            replace: String::new(),
            regex: false,
            match_case: false,
            ext_too: false,
            case: Case::Unchanged,
            case_of: CaseOf::Name,
            counter: Counter::default(),
        }
    }
}

/// An item of the batch, in the order the counter counts them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub is_dir: bool,
    /// Unticked: not renamed (and not counted).
    pub ticked: bool,
    /// A new name typed for this row alone, instead of the pattern's.
    pub manual: Option<String>,
}

impl Row {
    pub fn new(name: impl Into<String>, is_dir: bool) -> Row {
        Row { name: name.into(), is_dir, ticked: true, manual: None }
    }
}

/// Which field of the dialog something is wrong with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Name,
    Ext,
    Find,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    pub field: Field,
    /// Where in the field (in characters), if it is about a place.
    pub at: Option<usize>,
    pub message: String,
}

/// What happens to a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Renamed to `Outcome::new`.
    Renamed,
    /// Its new name is its name.
    Unchanged,
    /// Not ticked: not renamed.
    Unticked,
    /// Waits for values of a column still being read.
    Waiting,
    /// Can't be renamed to its new name: why.
    Problem(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub new: String,
    pub state: State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    pub renamed: usize,
    pub unchanged: usize,
    pub unticked: usize,
    pub waiting: usize,
    pub problems: usize,
}

/// The new names of all rows, as the dialog shows them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Preview {
    pub error: Option<FieldError>,
    pub rows: Vec<Outcome>,
    pub counts: Counts,
    /// Columns used whose value some items don't have: (label, how many).
    pub missing: Vec<(String, usize)>,
}

impl Preview {
    /// Rename can start: something to rename, and nothing wrong or pending.
    pub fn ready(&self) -> bool {
        self.error.is_none() && self.counts.problems == 0 && self.counts.waiting == 0 && self.counts.renamed > 0
    }

    /// (old name, new name) of each row to rename.
    pub fn renames(&self, rows: &[Row]) -> Vec<(String, String)> {
        rows.iter()
            .zip(&self.rows)
            .filter(|(_, o)| o.state == State::Renamed)
            .map(|(r, o)| (r.name.clone(), o.new.clone()))
            .collect()
    }
}

/// The folder the batch is in, as far as the preview needs it.
pub struct Folder<'a> {
    /// The folder's own name, for `[P]`.
    pub name: &'a str,
    pub sep: &'a str,
    pub rules: &'a NameRules,
    pub columns: &'a [ColumnDef],
    /// Names of the folder's items that are not rows.
    pub others: &'a [String],
}

/// The value of a column for a row: `None` while it isn't known yet.
pub type Lookup<'a> = dyn Fn(usize, &ColumnDef) -> Option<Value> + 'a;

/// A column value as text in a name, in format `fmt`.
pub fn format_value(def: &ColumnDef, value: &Value, fmt: Option<&str>) -> String {
    match (def.kind, value) {
        (_, Value::Null) => String::new(),
        (ColumnType::DateTime, v) => v.as_i64().map(|s| date::format(s, fmt.unwrap_or(date::DEFAULT))).unwrap_or_default(),
        (ColumnType::Size, v) if fmt == Some("h") => v.as_i64().map(|b| crate::fmt::size(b.max(0) as u64)).unwrap_or_default(),
        (_, Value::Int(i)) => i.to_string(),
        (_, Value::Float(f)) => f.to_string(),
        (_, Value::Text(t)) => t.clone(),
    }
}

/// Checks the columns a template uses against those of the folder.
fn check_columns(t: &Template, columns: &[ColumnDef], field: Field) -> Result<(), FieldError> {
    for (key, fmt) in t.columns() {
        let err = |message: String| FieldError { field, at: None, message };
        let Some(def) = columns.iter().find(|c| c.key == key) else {
            let keys: Vec<&str> = columns.iter().map(|c| c.key.as_str()).collect();
            return Err(err(format!("No column “{key}” here (there are: {})", keys.join(", "))));
        };
        match (def.kind, fmt) {
            (_, None) | (ColumnType::DateTime, Some(_)) | (ColumnType::Size, Some("h")) => {}
            (ColumnType::Size, Some(f)) => return Err(err(format!("[={key}:{f}]: sizes have only the format h (as in 1.2 MB)"))),
            (_, Some(f)) => return Err(err(format!("[={key}:{f}]: only dates and sizes have formats"))),
        }
    }
    Ok(())
}

/// Find and replace, as the dialog sets it.
struct Replacer {
    re: Regex,
    with: String,
    expand: bool,
}

impl Replacer {
    fn new(o: &Options) -> Result<Option<Replacer>, FieldError> {
        if o.find.is_empty() {
            return Ok(None);
        }
        let pattern = if o.regex { o.find.clone() } else { regex::escape(&o.find) };
        let re = RegexBuilder::new(&pattern).case_insensitive(!o.match_case).build().map_err(|e| FieldError {
            field: Field::Find,
            at: None,
            message: format!("Not a regular expression: {}", e.to_string().lines().last().unwrap_or_default().trim()),
        })?;
        Ok(Some(Replacer { re, with: o.replace.clone(), expand: o.regex }))
    }

    fn apply(&self, s: &str) -> String {
        if self.expand {
            self.re.replace_all(s, self.with.as_str()).into_owned()
        } else {
            self.re.replace_all(s, NoExpand(&self.with)).into_owned()
        }
    }
}

fn join(stem: &str, ext: &str) -> String {
    if ext.is_empty() {
        stem.to_owned()
    } else {
        format!("{stem}.{ext}")
    }
}

/// The new name of every row, and what is wrong.
pub fn preview(rows: &[Row], o: &Options, folder: &Folder<'_>, value: &Lookup<'_>) -> Preview {
    let mut p = Preview::default();
    let parsed = Template::parse(&o.name)
        .map_err(|e| FieldError { field: Field::Name, at: Some(e.at), message: e.message })
        .and_then(|n| check_columns(&n, folder.columns, Field::Name).map(|_| n))
        .and_then(|n| {
            let e = Template::parse(&o.ext).map_err(|e| FieldError { field: Field::Ext, at: Some(e.at), message: e.message })?;
            check_columns(&e, folder.columns, Field::Ext)?;
            Ok((n, e))
        })
        .and_then(|t| Replacer::new(o).map(|r| (t, r)));
    let ((name_t, ext_t), replacer) = match parsed {
        Ok(v) => v,
        Err(e) => {
            p.error = Some(e);
            p.rows = rows.iter().map(|r| Outcome { new: r.name.clone(), state: State::Unchanged }).collect();
            p.counts.unchanged = rows.len();
            return p;
        }
    };
    let mut missing: HashMap<&str, usize> = HashMap::new();
    let mut index = 0u64;
    for (i, r) in rows.iter().enumerate() {
        if !r.ticked {
            p.rows.push(Outcome { new: r.name.clone(), state: State::Unticked });
            continue;
        }
        let n = index;
        index += 1;
        if let Some(m) = &r.manual {
            p.rows.push(Outcome { new: m.clone(), state: State::Renamed });
            continue;
        }
        let column = |key: &str, fmt: Option<&str>| -> Option<String> {
            let def = folder.columns.iter().find(|c| c.key == key)?;
            let v = match def.kind {
                ColumnType::Name => Value::Text(split_ext(&r.name, r.is_dir).0.to_owned()),
                ColumnType::Ext => Value::Text(split_ext(&r.name, r.is_dir).1.to_owned()),
                _ if def.lazy && !def.applies_to_item(&r.name, r.is_dir) => Value::Null,
                _ => value(i, def)?,
            };
            Some(format_value(def, &v, fmt))
        };
        let item = template::Item { name: &r.name, is_dir: r.is_dir, parent: folder.name, index: n, counter: o.counter, column: &column };
        let (Some(mut stem), Some(mut ext)) = (name_t.eval(&item), ext_t.eval(&item)) else {
            p.rows.push(Outcome { new: String::new(), state: State::Waiting });
            continue;
        };
        for (key, _) in name_t.columns().chain(ext_t.columns()) {
            if let Some(def) = folder.columns.iter().find(|c| c.key == key && !c.kind.is_derived()) {
                let null = if def.lazy && !def.applies_to_item(&r.name, r.is_dir) { true } else { value(i, def).is_some_and(|v| v.is_null()) };
                if null {
                    *missing.entry(def.label.as_str()).or_default() += 1;
                }
            }
        }
        if let Some(rep) = &replacer {
            if o.ext_too {
                let all = rep.apply(&join(&stem, &ext));
                let (s, e) = split_ext(&all, r.is_dir);
                (stem, ext) = (s.to_owned(), e.to_owned());
            } else {
                stem = rep.apply(&stem);
            }
        }
        if matches!(o.case_of, CaseOf::Name | CaseOf::Both) {
            stem = apply_case(&stem, o.case, false);
        }
        if matches!(o.case_of, CaseOf::Ext | CaseOf::Both) {
            ext = apply_case(&ext, o.case, false);
        }
        p.rows.push(Outcome { new: join(&stem, &ext), state: State::Renamed });
    }
    // Unchanged, and what the plugin won't accept.
    for (r, out) in rows.iter().zip(p.rows.iter_mut()) {
        if out.state != State::Renamed {
            continue;
        }
        if out.new == r.name {
            out.state = State::Unchanged;
        } else if !folder.sep.is_empty() && out.new.contains(folder.sep) {
            out.state = State::Problem(format!("Names can't contain {}: that would move the item", folder.sep));
        } else if let Err(e) = folder.rules.check(&out.new) {
            out.state = State::Problem(e);
        }
    }
    // Two items under one name.
    let key = |s: &str| plan::key(folder.rules, s);
    let mut final_names: HashMap<String, Vec<Option<usize>>> = HashMap::new();
    for other in folder.others {
        final_names.entry(key(other)).or_default().push(None);
    }
    for (i, (r, out)) in rows.iter().zip(&p.rows).enumerate() {
        let name = if out.state == State::Renamed { &out.new } else { &r.name };
        final_names.entry(key(name)).or_default().push(Some(i));
    }
    for i in 0..rows.len() {
        if p.rows[i].state != State::Renamed {
            continue;
        }
        let holders = &final_names[&key(&p.rows[i].new)];
        let renamed_other = holders.iter().flatten().find(|&&j| j != i && p.rows[j].state == State::Renamed);
        let problem = if let Some(&j) = renamed_other {
            Some(format!("Same new name as “{}”", rows[j].name))
        } else if holders.len() > 1 {
            Some("Same name as an item not being renamed".to_owned())
        } else {
            None
        };
        if let Some(problem) = problem {
            p.rows[i].state = State::Problem(problem);
        }
    }
    for out in &p.rows {
        match out.state {
            State::Renamed => p.counts.renamed += 1,
            State::Unchanged => p.counts.unchanged += 1,
            State::Unticked => p.counts.unticked += 1,
            State::Waiting => p.counts.waiting += 1,
            State::Problem(_) => p.counts.problems += 1,
        }
    }
    let mut missing: Vec<(String, usize)> = missing.into_iter().map(|(k, n)| (k.to_owned(), n)).collect();
    missing.sort();
    p.missing = missing;
    p
}

/// The renames of `renames` in an order that works (see [`plan::plan`]).
pub fn plan(renames: &[(String, String)], others: &[String], rules: &NameRules) -> Result<Vec<Step>, String> {
    plan::plan(renames, others, rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols() -> Vec<ColumnDef> {
        let mut version = ColumnDef::new("version", "Version", ColumnType::Version);
        version.lazy = true;
        version.exts = vec!["dll".into(), "exe".into()];
        vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef::new("ext", "Ext", ColumnType::Ext),
            ColumnDef::new("size", "Size", ColumnType::Size),
            ColumnDef::new("modified", "Modified", ColumnType::DateTime),
            version,
        ]
    }

    fn windows() -> NameRules {
        NameRules {
            forbidden: "<>:\"/\\|?*".into(),
            reserved: vec!["CON".into()],
            no_trailing: ". ".into(),
            max_len: Some(255),
            case_sensitive: false,
        }
    }

    fn run(names: &[&str], others: &[&str], o: &Options) -> Preview {
        let rows: Vec<Row> = names.iter().map(|n| Row::new(*n, !n.contains('.'))).collect();
        run_rows(&rows, others, o)
    }

    fn run_rows(rows: &[Row], others: &[&str], o: &Options) -> Preview {
        let rules = windows();
        let columns = cols();
        let others: Vec<String> = others.iter().map(|s| s.to_string()).collect();
        let folder = Folder { name: "Photos", sep: "\\", rules: &rules, columns: &columns, others: &others };
        let value = |i: usize, def: &ColumnDef| -> Option<Value> {
            match def.key.as_str() {
                "size" => Some(Value::Int(1000 + i as i64)),
                "version" if rows[i].name.starts_with("slow") => None,
                "version" => Some(if i == 0 { Value::Null } else { Value::Text("1.2".into()) }),
                _ => Some(Value::Null),
            }
        };
        preview(rows, o, &folder, &value)
    }

    fn news(p: &Preview) -> Vec<&str> {
        p.rows.iter().map(|o| o.new.as_str()).collect()
    }

    #[test]
    fn counter_and_templates() {
        let o = Options { name: "[N]_[C:3]".into(), ..Options::default() };
        let p = run(&["IMG_1.jpg", "IMG_2.jpg", "docs"], &[], &o);
        assert_eq!(news(&p), ["IMG_1_001.jpg", "IMG_2_002.jpg", "docs_003"]);
        assert!(p.ready());
        assert_eq!(p.counts.renamed, 3);
    }

    #[test]
    fn find_replace_and_case() {
        let o = Options { find: "img_".into(), case: Case::Upper, case_of: CaseOf::Ext, ..Options::default() };
        assert_eq!(news(&run(&["IMG_1.jpg"], &[], &o)), ["1.JPG"]);
        let o = Options { find: "img_".into(), match_case: true, ..Options::default() };
        assert_eq!(run(&["IMG_1.jpg"], &[], &o).counts.unchanged, 1);
        let o = Options { find: r"(\d+)-(\d+)".into(), replace: "$2-$1".into(), regex: true, ..Options::default() };
        assert_eq!(news(&run(&["a 1-2.txt"], &[], &o)), ["a 2-1.txt"]);
        // Literal: no $ expansion; the extension only with "Ext too".
        let o = Options { find: "t".into(), replace: "$1".into(), ..Options::default() };
        assert_eq!(news(&run(&["t.txt"], &[], &o)), ["$1.txt"]);
        let o = Options { find: ".txt".into(), replace: ".md".into(), ext_too: true, ..Options::default() };
        assert_eq!(news(&run(&["a.txt"], &[], &o)), ["a.md"]);
        let o = Options { case: Case::Title, case_of: CaseOf::Both, ..Options::default() };
        assert_eq!(news(&run(&["my holiday PHOTOS.JPG"], &[], &o)), ["My Holiday Photos.Jpg"]);
        let o = Options { case: Case::First, ..Options::default() };
        assert_eq!(news(&run(&["my HOLIDAY.JPG"], &[], &o)), ["My holiday.JPG"]);
    }

    #[test]
    fn field_errors() {
        let o = Options { name: "[N".into(), ..Options::default() };
        let e = run(&["a.txt"], &[], &o).error.unwrap();
        assert_eq!((e.field, e.at), (Field::Name, Some(0)));
        let o = Options { ext: "[=colour]".into(), ..Options::default() };
        assert_eq!(run(&["a.txt"], &[], &o).error.unwrap().field, Field::Ext);
        let o = Options { name: "[=size:YYYY]".into(), ..Options::default() };
        assert!(run(&["a.txt"], &[], &o).error.unwrap().message.contains("format h"));
        let o = Options { find: "(".into(), regex: true, ..Options::default() };
        let p = run(&["a.txt"], &[], &o);
        assert_eq!(p.error.as_ref().unwrap().field, Field::Find);
        assert!(!p.ready());
    }

    #[test]
    fn problems() {
        // Invalid names.
        let o = Options { name: "[N]?".into(), ..Options::default() };
        assert!(matches!(&run(&["a.txt"], &[], &o).rows[0].state, State::Problem(m) if m.contains("can't contain")));
        let o = Options { name: "x\\[N]".into(), ..Options::default() };
        assert!(matches!(&run(&["a.txt"], &[], &o).rows[0].state, State::Problem(m) if m.contains("move")));
        // Two rows, one name; a name held by an item not renamed (case ignored).
        let o = Options { name: "same".into(), ..Options::default() };
        let p = run(&["a.txt", "b.txt"], &[], &o);
        assert_eq!(p.counts.problems, 2);
        let o = Options { name: "[N]2".into(), ..Options::default() };
        let p = run(&["a.txt"], &["A2.TXT"], &o);
        assert_eq!(p.rows[0].state, State::Problem("Same name as an item not being renamed".into()));
        assert!(!p.ready());
        // Swapping names is fine; so is a change of case only.
        let rows = vec![
            Row { manual: Some("b.txt".into()), ..Row::new("a.txt", false) },
            Row { manual: Some("a.txt".into()), ..Row::new("b.txt", false) },
            Row { manual: Some("C.txt".into()), ..Row::new("c.txt", false) },
        ];
        let p = run_rows(&rows, &[], &Options::default());
        assert!(p.ready(), "{p:?}");
        assert_eq!(p.counts.renamed, 3);
    }

    #[test]
    fn unticked_rows() {
        let o = Options { name: "[C]".into(), ..Options::default() };
        let mut rows: Vec<Row> = ["x.txt", "y.txt", "z.txt"].iter().map(|n| Row::new(*n, false)).collect();
        rows[0].ticked = false;
        let p = run_rows(&rows, &[], &o);
        // Not counted: numbering without gaps.
        assert_eq!(news(&p), ["x.txt", "1.txt", "2.txt"]);
        assert_eq!(p.counts.unticked, 1);
        // An unticked row keeps its name, which another row can't take.
        let o = Options { name: "x".into(), ..Options::default() };
        let mut rows = vec![Row::new("x.txt", false), Row::new("y.txt", false)];
        rows[0].ticked = false;
        assert!(matches!(run_rows(&rows, &[], &o).rows[1].state, State::Problem(_)));
    }

    #[test]
    fn columns() {
        let o = Options { name: "[N] [=size] [=version]".into(), ..Options::default() };
        let p = run(&["a.dll", "b.dll", "c.txt"], &[], &o);
        assert_eq!(news(&p), ["a 1000 .dll", "b 1001 1.2.dll", "c 1002 .txt"]);
        // Version not for a, nor for c (no dll): two items without it.
        assert_eq!(p.missing, vec![("Version".to_owned(), 2)]);
        // Still being read: waits.
        let p = run(&["slow.dll", "b.dll"], &[], &o);
        assert_eq!(p.rows[0].state, State::Waiting);
        assert!(!p.ready());
        let o = Options { name: "[=name]-[=modified]".into(), ..Options::default() };
        assert_eq!(news(&run(&["a.txt"], &[], &o)), ["a-.txt"]);
    }

    #[test]
    fn case_helpers() {
        assert_eq!(apply_case("o'neil and DON'T", Case::Title, false), "O'neil And Don't");
        assert_eq!(apply_case("x", Case::Title, true), "x");
        assert_eq!(Case::from_key("upper"), Case::Upper);
        assert_eq!(CaseOf::from_key("nope"), CaseOf::Name);
    }
}
