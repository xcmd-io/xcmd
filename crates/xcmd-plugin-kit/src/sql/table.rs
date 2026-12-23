//! Results as the console shows them: tables that fit the terminal's
//! width (numbers right-aligned, NULL dimmed, cells too wide cut with …),
//! or with `\x` one row at a time, a line per column.

use unicode_width::UnicodeWidthChar;

/// A column of a console result: its name, and whether it holds numbers
/// (shown right-aligned).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleColumn {
    pub name: String,
    pub number: bool,
}

pub const DIM: &str = "\x1b[2m";
pub const BOLD: &str = "\x1b[1m";
pub const RED: &str = "\x1b[31m";
pub const YELLOW: &str = "\x1b[33m";
pub const RESET: &str = "\x1b[0m";

/// A result set as read so far: at most `limit` rows kept, the others
/// counted.
pub struct ResultSet {
    pub columns: Vec<ConsoleColumn>,
    pub rows: Vec<Vec<Option<String>>>,
    pub more: u64,
}

impl ResultSet {
    pub fn new(columns: Vec<ConsoleColumn>) -> Self {
        Self { columns, rows: Vec::new(), more: 0 }
    }

    pub fn add(&mut self, row: Vec<Option<String>>, limit: usize) {
        if self.rows.len() < limit {
            self.rows.push(row);
        } else {
            self.more += 1;
        }
    }
}

/// `text` in one line: control characters as spaces (a line break as ↵).
fn one_line(text: &str) -> String {
    text.chars()
        .filter(|&c| c != '\r')
        .map(|c| match c {
            '\n' => '↵',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect()
}

fn width(text: &str) -> usize {
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// `text` cut to `max` columns, with … if cut.
fn cut(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in text.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > max {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// `text` padded to `w` columns, at the right if `right`.
fn pad(text: &str, w: usize, right: bool) -> String {
    let fill = " ".repeat(w.saturating_sub(width(text)));
    if right { format!("{fill}{text}") } else { format!("{text}{fill}") }
}

/// The narrowest a column is made to fit the terminal.
const MIN: usize = 3;
/// The widest a column is, even with room.
const MAX: usize = 60;

/// Columns' widths that fit `room`: as their widest value and name (at
/// most `MAX`), the widest narrowed first. None: they don't fit even at
/// `MIN` (or the name's width, if smaller) each.
fn fit(set: &ResultSet, room: usize) -> Option<Vec<usize>> {
    let n = set.columns.len();
    let mut widths: Vec<usize> = set
        .columns
        .iter()
        .enumerate()
        .map(|(c, col)| {
            let values = set.rows.iter().map(|r| r.get(c).and_then(Option::as_deref).map_or(4, |v| width(&one_line(v))));
            values.chain([width(&col.name)]).max().unwrap_or(0).clamp(1, MAX)
        })
        .collect();
    // Each column: a space either side, and a separator between.
    let total = |w: &[usize]| w.iter().sum::<usize>() + 3 * n.saturating_sub(1) + 2;
    let least: Vec<usize> = widths.iter().map(|&w| w.min(MIN)).collect();
    if total(&least) > room {
        return None;
    }
    while total(&widths) > room {
        let widest = (0..n).max_by_key(|&c| widths[c]).unwrap_or(0);
        widths[widest] -= 1;
    }
    Some(widths)
}

/// `set` drawn `room` columns wide; as `vertical` if asked, or if its
/// columns don't fit side by side.
pub fn render(set: &ResultSet, room: usize, vertical: bool, out: &mut String) {
    match fit(set, room).filter(|_| !vertical) {
        Some(widths) => table(set, &widths, out),
        None => rows(set, room, out),
    }
    if set.more > 0 {
        out.push_str(&format!("{DIM}… {} more rows{RESET}\r\n", group(set.more)));
    }
}

/// `n` with thousands separated by commas.
pub fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn table(set: &ResultSet, widths: &[usize], out: &mut String) {
    let sep = format!("{DIM}│{RESET}");
    let head: Vec<String> =
        set.columns.iter().zip(widths).map(|(c, &w)| format!("{BOLD}{}{RESET}", pad(&cut(&one_line(&c.name), w), w, c.number))).collect();
    out.push(' ');
    out.push_str(&head.join(&format!(" {sep} ")));
    out.push_str("\r\n");
    let line: Vec<String> = widths.iter().map(|&w| "─".repeat(w + 2)).collect();
    out.push_str(&format!("{DIM}{}{RESET}\r\n", line.join("┼")));
    for row in &set.rows {
        let cells: Vec<String> = set
            .columns
            .iter()
            .zip(widths)
            .enumerate()
            .map(|(c, (col, &w))| match row.get(c).and_then(Option::as_deref) {
                None => format!("{DIM}{}{RESET}", pad(&cut("NULL", w), w, col.number)),
                Some(v) => pad(&cut(&one_line(v), w), w, col.number),
            })
            .collect();
        out.push(' ');
        out.push_str(&cells.join(&format!(" {sep} ")));
        out.push_str("\r\n");
    }
}

/// One row at a time: a heading, then a line per column.
fn rows(set: &ResultSet, room: usize, out: &mut String) {
    let name_w = set.columns.iter().map(|c| width(&c.name)).max().unwrap_or(0).min(room / 3).max(1);
    let value_w = room.saturating_sub(name_w + 4).max(MIN);
    for (i, row) in set.rows.iter().enumerate() {
        let heading = format!("─[ {} ]", i + 1);
        let rest = room.saturating_sub(width(&heading));
        out.push_str(&format!("{DIM}{heading}{}{RESET}\r\n", "─".repeat(rest)));
        for (c, col) in set.columns.iter().enumerate() {
            let name = pad(&cut(&one_line(&col.name), name_w), name_w, false);
            let value = match row.get(c).and_then(Option::as_deref) {
                None => format!("{DIM}NULL{RESET}"),
                Some(v) => cut(&one_line(v), value_w),
            };
            out.push_str(&format!("{BOLD}{name}{RESET} {DIM}│{RESET} {value}\r\n"));
        }
    }
    if set.rows.is_empty() {
        let names: Vec<&str> = set.columns.iter().map(|c| c.name.as_str()).collect();
        out.push_str(&format!("{DIM}(no rows: {}){RESET}\r\n", cut(&names.join(", "), room.saturating_sub(12))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What's shown, without colors.
    fn plain(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else if c != '\r' {
                out.push(c);
            }
        }
        out
    }

    fn set() -> ResultSet {
        let col = |name: &str, number: bool| ConsoleColumn { name: name.into(), number };
        let mut set = ResultSet::new(vec![col("Id", true), col("Name", false), col("Note", false)]);
        set.add(vec![Some("1".into()), Some("Ann".into()), None], 2);
        set.add(vec![Some("12".into()), Some("Bob\nSmith".into()), Some("a long note that will not fit".into())], 2);
        set.add(vec![Some("13".into()), None, None], 2);
        set
    }

    #[test]
    fn a_result_set_is_a_table_that_fits_the_width() {
        let mut out = String::new();
        render(&set(), 80, false, &mut out);
        assert_eq!(
            plain(&out),
            " Id │ Name      │ Note                         \n\
             ────┼───────────┼───────────────────────────────\n\
             \x20 1 │ Ann       │ NULL                         \n\
             \x2012 │ Bob↵Smith │ a long note that will not fit\n\
             … 1 more rows\n"
        );
        // Narrow: the widest column gives way first.
        let mut out = String::new();
        render(&set(), 30, false, &mut out);
        let lines: Vec<String> = plain(&out).lines().map(str::to_owned).collect();
        assert_eq!(lines[3], " 12 │ Bob↵Smith │ a long not…");
        assert!(lines.iter().all(|l| l.chars().count() <= 30), "{lines:?}");
    }

    #[test]
    fn rows_are_shown_one_by_one_when_asked_or_too_wide() {
        let mut out = String::new();
        render(&set(), 40, true, &mut out);
        let shown = plain(&out);
        assert!(shown.starts_with("─[ 1 ]──"), "{shown}");
        assert!(shown.contains("\nName │ Bob↵Smith\n"), "{shown}");
        // Too many columns for the width: one by one too.
        let mut out = String::new();
        render(&set(), 12, false, &mut out);
        assert!(plain(&out).starts_with("─[ 1 ]"));
    }

    #[test]
    fn counts_are_grouped() {
        assert_eq!((group(5), group(12_345), group(1_000_000)), ("5".into(), "12,345".into(), "1,000,000".into()));
    }
}
