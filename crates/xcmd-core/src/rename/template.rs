//! The name and extension templates of Multi-rename: text with
//! placeholders in square brackets, evaluated once for each item.
//!
//! | placeholder              | value                                           |
//! |--------------------------|-------------------------------------------------|
//! | `[N]`                    | the name without its extension                  |
//! | `[N2-5]` `[N3]` `[N-4,2]` `[N3-]` | characters 2 to 5, the 3rd, 2 from the 4th from the end, from the 3rd on |
//! | `[E]`, `[E1-2]`          | the extension, and parts of it                  |
//! | `[P]`                    | the name of the folder the item is in           |
//! | `[C]` `[C:3]` `[C10+5:3]` | the counter; start, step and digits override the dialog's |
//! | `[U]` `[L]` `[F]` `[n]`  | what follows in upper case, lower case, title case, unchanged |
//! | `[=key]` `[=key:fmt]`    | the value of the plugin's column `key`          |
//! | `[[`                     | a `[`                                           |
//!
//! Characters count from 1, from the start, or with a minus from the end
//! (`-1` is the last one), by character, not by byte.

use super::Case;

/// A part of a name: which characters of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    /// First character: 1 is the first, -1 the last.
    pub start: i64,
    pub end: RangeEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeEnd {
    /// Just the start character (`[N3]`).
    One,
    /// Up to this character, included (`[N2-5]`, `[N2--2]`).
    To(i64),
    /// To the end (`[N3-]`).
    ToEnd,
    /// This many characters (`[N-4,2]`).
    Len(usize),
}

impl Range {
    /// The characters of `s` it stands for.
    pub fn apply(&self, s: &str) -> String {
        let chars: Vec<char> = s.chars().collect();
        let n = chars.len() as i64;
        let start = if self.start > 0 { self.start - 1 } else { n + self.start };
        let start = start.clamp(0, n);
        let end = match self.end {
            RangeEnd::One => start + 1,
            RangeEnd::To(e) if e > 0 => e,
            RangeEnd::To(e) => n + e + 1,
            RangeEnd::ToEnd => n,
            RangeEnd::Len(l) => start.saturating_add(l as i64),
        };
        let end = end.clamp(start, n);
        chars[start as usize..end as usize].iter().collect()
    }
}

/// The counter, as a placeholder may set it (each part overrides the
/// dialog's Counter fields).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CounterSpec {
    pub start: Option<i64>,
    pub step: Option<i64>,
    pub digits: Option<usize>,
}

/// The Counter fields of the dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counter {
    pub start: i64,
    pub step: i64,
    pub digits: usize,
}

impl Default for Counter {
    fn default() -> Self {
        Counter { start: 1, step: 1, digits: 1 }
    }
}

impl Counter {
    /// The counter's text for the item number `index` (from 0).
    pub fn text(&self, spec: &CounterSpec, index: u64) -> String {
        let start = spec.start.unwrap_or(self.start);
        let step = spec.step.unwrap_or(self.step);
        let digits = spec.digits.unwrap_or(self.digits).min(20);
        let v = (start as i128) + (step as i128) * (index as i128);
        let digits_text = format!("{:0digits$}", v.unsigned_abs());
        if v < 0 {
            format!("-{digits_text}")
        } else {
            digits_text
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Text(String),
    /// The name without its extension, or a part of it (`None`: all).
    Name(Option<Range>),
    Ext(Option<Range>),
    Parent,
    Counter(CounterSpec),
    /// What follows in this case (until the next one).
    Case(Case),
    /// The value of a plugin's column, with an optional format.
    Column { key: String, fmt: Option<String> },
}

/// A template that could not be read: where (in characters, from 0) and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateError {
    pub at: usize,
    pub message: String,
}

/// A parsed template.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Template {
    pub pieces: Vec<Piece>,
}

/// What a template is evaluated for: one item.
pub struct Item<'a> {
    /// The full name (with the extension).
    pub name: &'a str,
    pub is_dir: bool,
    /// The name of the folder it is in.
    pub parent: &'a str,
    /// Its number among the items renamed, from 0 (for the counter).
    pub index: u64,
    pub counter: Counter,
    /// The value of column `key` in format `fmt`, as text; `None` while it
    /// isn't known yet (a lazy column still being read).
    pub column: &'a dyn Fn(&str, Option<&str>) -> Option<String>,
}

impl Template {
    pub fn parse(text: &str) -> Result<Template, TemplateError> {
        let chars: Vec<char> = text.chars().collect();
        let mut pieces = Vec::new();
        let mut lit = String::new();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c != '[' {
                lit.push(c);
                i += 1;
                continue;
            }
            if chars.get(i + 1) == Some(&'[') {
                lit.push('[');
                i += 2;
                continue;
            }
            let Some(close) = chars[i + 1..].iter().position(|&c| c == ']').map(|p| i + 1 + p) else {
                return Err(TemplateError { at: i, message: "“[” without “]”: type [[ for a [".into() });
            };
            let inner: String = chars[i + 1..close].iter().collect();
            let piece = placeholder(&inner).map_err(|message| TemplateError { at: i, message })?;
            if !lit.is_empty() {
                pieces.push(Piece::Text(std::mem::take(&mut lit)));
            }
            pieces.push(piece);
            i = close + 1;
        }
        if !lit.is_empty() {
            pieces.push(Piece::Text(lit));
        }
        Ok(Template { pieces })
    }

    /// The columns it uses (`[=key]`), each with its format.
    pub fn columns(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.pieces.iter().filter_map(|p| match p {
            Piece::Column { key, fmt } => Some((key.as_str(), fmt.as_deref())),
            _ => None,
        })
    }

    /// The text for `item`; `None` while a column value isn't known yet.
    pub fn eval(&self, item: &Item<'_>) -> Option<String> {
        let (stem, ext) = super::split_ext(item.name, item.is_dir);
        let mut out = String::new();
        let mut case = Case::Unchanged;
        for p in &self.pieces {
            let text = match p {
                Piece::Case(c) => {
                    case = *c;
                    continue;
                }
                Piece::Text(t) => t.clone(),
                Piece::Name(r) => r.map_or_else(|| stem.to_owned(), |r| r.apply(stem)),
                Piece::Ext(r) => r.map_or_else(|| ext.to_owned(), |r| r.apply(ext)),
                Piece::Parent => item.parent.to_owned(),
                Piece::Counter(spec) => item.counter.text(spec, item.index),
                Piece::Column { key, fmt } => (item.column)(key, fmt.as_deref())?,
            };
            let word_before = out.chars().last().is_some_and(char::is_alphanumeric);
            out.push_str(&super::apply_case(&text, case, word_before));
        }
        Some(out)
    }
}

/// One placeholder, from what is between `[` and `]`.
fn placeholder(inner: &str) -> Result<Piece, String> {
    let mut it = inner.chars();
    let Some(first) = it.next() else {
        return Err("Empty [ ]: type [[ for a [".into());
    };
    let rest = it.as_str();
    let bare = |p: Piece| if rest.is_empty() { Ok(p) } else { Err(format!("Unknown placeholder [{inner}]")) };
    match first {
        'N' => Ok(Piece::Name(range(rest, inner)?)),
        'E' => Ok(Piece::Ext(range(rest, inner)?)),
        'P' => bare(Piece::Parent),
        'U' => bare(Piece::Case(Case::Upper)),
        'L' => bare(Piece::Case(Case::Lower)),
        'F' => bare(Piece::Case(Case::Title)),
        'n' => bare(Piece::Case(Case::Unchanged)),
        'C' => Ok(Piece::Counter(counter(rest, inner)?)),
        '=' => {
            let (key, fmt) = match rest.split_once(':') {
                Some((k, f)) => (k, Some(f.to_owned())),
                None => (rest, None),
            };
            if key.is_empty() {
                return Err("Type a column after [=, e.g. [=modified]".into());
            }
            Ok(Piece::Column { key: key.to_owned(), fmt })
        }
        _ => Err(format!("Unknown placeholder [{inner}]")),
    }
}

/// A signed number at the start of `s`, and what follows it.
fn number(s: &str) -> Option<(i64, &str)> {
    let digits_from = usize::from(s.starts_with('-') || s.starts_with('+'));
    let len = s[digits_from..].chars().take_while(char::is_ascii_digit).count();
    if len == 0 {
        return None;
    }
    let end = digits_from + len;
    s[..end].parse().ok().map(|n| (n, &s[end..]))
}

/// `2-5`, `3`, `-4,2`, `3-`, `2--2` after `N` or `E` (empty: all of it).
fn range(s: &str, inner: &str) -> Result<Option<Range>, String> {
    if s.is_empty() {
        return Ok(None);
    }
    let bad = || format!("Unknown placeholder [{inner}]: write e.g. [N2-5], [N3], [N-4,2] or [N3-]");
    let (start, rest) = number(s).ok_or_else(bad)?;
    if start == 0 {
        return Err(format!("[{inner}]: characters count from 1 (or from -1 at the end)"));
    }
    let end = if rest.is_empty() {
        RangeEnd::One
    } else if let Some(len) = rest.strip_prefix(',') {
        RangeEnd::Len(len.parse().map_err(|_| bad())?)
    } else if let Some(to) = rest.strip_prefix('-') {
        if to.is_empty() {
            RangeEnd::ToEnd
        } else {
            match number(to) {
                Some((0, _)) => return Err(format!("[{inner}]: characters count from 1 (or from -1 at the end)")),
                Some((e, "")) => RangeEnd::To(e),
                _ => return Err(bad()),
            }
        }
    } else {
        return Err(bad());
    };
    Ok(Some(Range { start, end }))
}

/// `10+5:3` after `C`: start, `+`step, `:`digits, each optional.
fn counter(s: &str, inner: &str) -> Result<CounterSpec, String> {
    let bad = || format!("Unknown placeholder [{inner}]: write e.g. [C], [C:3] or [C10+5:3]");
    let mut spec = CounterSpec::default();
    let mut rest = s;
    if !rest.starts_with(['+', ':']) && !rest.is_empty() {
        let (n, r) = number(rest).ok_or_else(bad)?;
        spec.start = Some(n);
        rest = r;
    }
    if let Some(r) = rest.strip_prefix('+') {
        let (n, r) = number(r).ok_or_else(bad)?;
        spec.step = Some(n);
        rest = r;
    }
    if let Some(r) = rest.strip_prefix(':') {
        let d: usize = r.parse().map_err(|_| bad())?;
        if d > 20 {
            return Err(format!("[{inner}]: at most 20 digits"));
        }
        spec.digits = Some(d);
        rest = "";
    }
    if !rest.is_empty() {
        return Err(bad());
    }
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(t: &str, name: &str, index: u64) -> String {
        let col = |key: &str, _: Option<&str>| (key == "size").then(|| "1200".to_owned());
        let item = Item { name, is_dir: false, parent: "Photos", index, counter: Counter::default(), column: &col };
        Template::parse(t).unwrap().eval(&item).unwrap()
    }

    #[test]
    fn placeholders() {
        assert_eq!(eval("[N]", "report.final.pdf", 0), "report.final");
        assert_eq!(eval("[E]", "report.final.pdf", 0), "pdf");
        assert_eq!(eval("[N]_[C:3]", "IMG_0001.jpg", 0), "IMG_0001_001");
        assert_eq!(eval("[C10+5:3]", "a", 2), "020");
        assert_eq!(eval("[C-1:2]", "a", 0), "-01");
        assert_eq!(eval("[C+-1]", "a", 3), "-2");
        assert_eq!(eval("[P] [N]", "a.txt", 0), "Photos a");
        assert_eq!(eval("[[[N]]", "a.txt", 0), "[a]");
        assert_eq!(eval("[=size] B", "a.txt", 0), "1200 B");
    }

    #[test]
    fn ranges() {
        assert_eq!(eval("[N2-5]", "abcdefg.x", 0), "bcde");
        assert_eq!(eval("[N3]", "abcdefg.x", 0), "c");
        assert_eq!(eval("[N-4,2]", "abcdefg.x", 0), "de");
        assert_eq!(eval("[N3-]", "abcdefg.x", 0), "cdefg");
        assert_eq!(eval("[N2--2]", "abcdefg.x", 0), "bcdef");
        assert_eq!(eval("[N-1]", "abcdefg.x", 0), "g");
        // By character, and out of range is empty.
        assert_eq!(eval("[N2-3]", "žluťoučký.txt", 0), "lu");
        assert_eq!(eval("[N20-30]", "abc", 0), "");
        assert_eq!(eval("[N-20,2]", "abc", 0), "ab");
    }

    #[test]
    fn case_in_template() {
        assert_eq!(eval("[U][N] [n][N]", "Hello world.txt", 0), "HELLO WORLD Hello world");
        assert_eq!(eval("[F][N]", "hello WORLD-x.txt", 0), "Hello World-X");
        assert_eq!(eval("[L]A[N]", "BC.txt", 0), "abc");
    }

    #[test]
    fn errors() {
        let err = |t: &str| Template::parse(t).unwrap_err();
        assert_eq!(err("ab[N").at, 2);
        assert!(err("[X]").message.contains("[X]"));
        assert!(err("[]").message.contains("Empty"));
        assert!(err("[N0]").message.contains("from 1"));
        assert!(err("[N2-x]").message.contains("[N2-x]"));
        assert!(err("[C:x]").message.contains("[C:x]"));
        assert!(err("[=]").message.contains("column"));
        assert!(err("[Px]").message.contains("[Px]"));
        assert_eq!(err("[N] [Q]").at, 4);
    }

    #[test]
    fn columns_used() {
        let t = Template::parse("[=modified:YYYY][N][=version]").unwrap();
        let cols: Vec<_> = t.columns().collect();
        assert_eq!(cols, vec![("modified", Some("YYYY")), ("version", None)]);
    }

    #[test]
    fn pending_column() {
        let col = |_: &str, _: Option<&str>| None;
        let item = Item { name: "a", is_dir: false, parent: "", index: 0, counter: Counter::default(), column: &col };
        assert_eq!(Template::parse("[=version]").unwrap().eval(&item), None);
    }
}
