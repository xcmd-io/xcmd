//! What the SQL plugins (SQL Server, MySQL and MariaDB) share: the
//! console's line editor ([`editor`]) and result tables ([`table`]), its
//! output and history, and the grid's open query of a table's rows
//! ([`grid`]).

pub mod editor;
pub mod grid;
pub mod table;

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use xcmd_core::csv_export;

use base64::Engine;
use xcmd_protocol::Response;

use crate::send;

/// Output to a console's terminal, sent in pieces the protocol allows.
pub struct Term {
    pub id: u64,
    pub buf: String,
}

impl Term {
    pub fn new(id: u64) -> Self {
        Self { id, buf: String::new() }
    }

    pub fn flush(&mut self) {
        let text = std::mem::take(&mut self.buf);
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let mut end = rest.len().min(8192);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            let data = base64::engine::general_purpose::STANDARD.encode(&rest.as_bytes()[..end]);
            send(Response::ShellData { id: self.id, data });
            rest = &rest[end..];
        }
    }

    /// A line, its colors reset at the end.
    pub fn line(&mut self, text: &str) {
        self.buf.push_str(text);
        self.buf.push_str(table::RESET);
        self.buf.push_str("\r\n");
    }
}

/// A console's history: one entry per line (a TOML string, its line
/// breaks escaped), in a file next to the settings.
pub struct History {
    path: Option<PathBuf>,
}

impl History {
    /// History entries kept.
    pub const KEPT: usize = 500;

    /// `name` (`mssql-history.txt`) next to the settings file.
    pub fn next_to_settings(name: &str) -> Self {
        Self { path: xcmd_core::config::config_file().and_then(|f| Some(f.parent()?.join(name))) }
    }

    pub fn at(path: Option<PathBuf>) -> Self {
        Self { path }
    }

    /// The entries kept, oldest first. A file grown to twice as many is
    /// written again, as long as kept.
    pub fn load(&self) -> Vec<String> {
        let Some(text) = self.path.as_deref().and_then(|p| std::fs::read_to_string(p).ok()) else { return Vec::new() };
        let entries: Vec<String> = text.lines().filter_map(entry).collect();
        let keep = entries.len().saturating_sub(Self::KEPT);
        let entries = entries[keep..].to_vec();
        if keep > Self::KEPT {
            if let Some(path) = &self.path {
                let _ = std::fs::write(path, entries.iter().map(|e| line(e) + "\n").collect::<String>());
            }
        }
        entries
    }

    /// Adds `entry` at the end of the file.
    pub fn append(&self, entry: &str) {
        use std::io::Write;
        let Some(path) = &self.path else { return };
        if entry.trim().is_empty() {
            return;
        }
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{}", line(entry));
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

/// `text` as a history line: a TOML basic string, its line breaks
/// escaped (toml would write a multi-line one).
fn line(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A history line read back.
fn entry(line: &str) -> Option<String> {
    let table: toml::Table = toml::from_str(&format!("e = {line}")).ok()?;
    table.get("e")?.as_str().map(str::to_owned)
}

/// The console's `:out file.csv`: the next result set goes to a CSV file
/// instead of the screen, as Excel here reads it (see
/// `xcmd_core::csv_export`).
#[derive(Default)]
pub struct CsvOut {
    next: Option<PathBuf>,
    open: Option<(PathBuf, csv_export::Writer<BufWriter<File>>, Vec<bool>)>,
}

impl CsvOut {
    /// The next result set goes to `path`.
    pub fn next_to(&mut self, path: PathBuf) {
        self.next = Some(path);
    }

    /// Where the next result set goes, if to a file.
    pub fn pending(&self) -> Option<&Path> {
        self.next.as_deref()
    }

    /// `:out` alone: the next result set is shown after all. True if one
    /// was to go to a file.
    pub fn cancel(&mut self) -> bool {
        self.next.take().is_some()
    }

    /// Whether the rows go to a file now.
    pub fn writing(&self) -> bool {
        self.open.is_some()
    }

    /// A result set begins: true if its rows go to the file (which is
    /// then written, its names first); an error if it can't be.
    pub fn begin(&mut self, columns: &[table::ConsoleColumn]) -> std::result::Result<bool, String> {
        let Some(path) = self.next.take() else { return Ok(false) };
        let options = csv_export::Options::default();
        let opened = File::create(&path).and_then(|file| {
            let mut writer = csv_export::Writer::new(BufWriter::new(file), options)?;
            writer.header(&columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>())?;
            Ok(writer)
        });
        match opened {
            Ok(writer) => {
                self.open = Some((path, writer, columns.iter().map(|c| c.number).collect()));
                Ok(true)
            }
            Err(e) => Err(format!("Can't write {}: {e}", path.display())),
        }
    }

    /// A row of the result set going to the file.
    pub fn row(&mut self, row: &[Option<String>]) -> std::result::Result<(), String> {
        let Some((path, writer, numbers)) = &mut self.open else { return Ok(()) };
        let fields = row.iter().enumerate().map(|(i, v)| match v {
            None => csv_export::Field::Null,
            Some(v) if numbers.get(i).copied().unwrap_or(false) => csv_export::Field::Number(v),
            Some(v) => csv_export::Field::Text(v),
        });
        writer.row(fields).map_err(|e| format!("Can't write {}: {e}", path.display()))
    }

    /// The result set ended: what to say about the file, if it went to one.
    pub fn end(&mut self) -> Option<std::result::Result<String, String>> {
        let (path, writer, _) = self.open.take()?;
        let rows = writer.rows;
        Some(match writer.finish().and_then(|mut out| std::io::Write::flush(&mut out)) {
            Ok(()) => Ok(format!("{} {} written to {}", table::group(rows), if rows == 1 { "row" } else { "rows" }, path.display())),
            Err(e) => Err(format!("Can't write {}: {e}", path.display())),
        })
    }
}

/// A path typed in the console (`:r`, `:out`): from the home folder, or
/// a full one (`~` the home folder too).
pub fn typed_path(arg: &str) -> PathBuf {
    match arg.strip_prefix('~') {
        Some(rest) => home().join(rest.trim_start_matches(['/', '\\'])),
        None => home().join(arg),
    }
}

/// The user's home folder (where `:r` finds scripts).
pub fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_writes_the_next_result_set_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.csv");
        let mut out = CsvOut::default();
        let columns = [table::ConsoleColumn { name: "name".into(), number: false }, table::ConsoleColumn { name: "n".into(), number: true }];
        assert_eq!(out.begin(&columns), Ok(false), "nothing asked");
        out.next_to(path.clone());
        assert_eq!(out.pending(), Some(path.as_path()));
        assert_eq!(out.begin(&columns), Ok(true));
        assert!(out.writing());
        out.row(&[Some("a,b".into()), Some("1.5".into())]).unwrap();
        out.row(&[None, Some("2".into())]).unwrap();
        assert!(out.end().unwrap().unwrap().starts_with("2 rows written to "));
        assert!(!out.writing() && out.end().is_none());
        assert_eq!(out.begin(&columns), Ok(false), "only the next one");
        let text = std::fs::read_to_string(&path).unwrap();
        let d = csv_export::list_separator();
        assert!(text.starts_with(&format!("\u{feff}name{d}n\r\n")), "{text:?}");
        assert_eq!(text.lines().count(), 3);
        out.next_to(dir.path().join("no-such-folder").join("x.csv"));
        assert!(out.begin(&columns).is_err());
        out.next_to(path);
        assert!(out.cancel());
    }

    #[test]
    fn history_keeps_entries_with_line_breaks_and_trims_itself() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::at(Some(dir.path().join("h.txt")));
        assert!(history.load().is_empty());
        history.append("select 1;");
        history.append("  ");
        history.append("select\n  \"x\";");
        history.append("a\\b\tc\u{7}");
        assert_eq!(history.load(), ["select 1;", "select\n  \"x\";", "a\\b\tc\u{7}"]);
        for i in 0..(2 * History::KEPT + 1) {
            history.append(&format!("q{i}"));
        }
        let kept = history.load();
        assert_eq!(kept.len(), History::KEPT);
        assert_eq!(kept.last().unwrap(), &format!("q{}", 2 * History::KEPT));
        let lines = std::fs::read_to_string(history.path().unwrap()).unwrap().lines().count();
        assert_eq!(lines, History::KEPT, "written again, as long as kept");
    }
}
