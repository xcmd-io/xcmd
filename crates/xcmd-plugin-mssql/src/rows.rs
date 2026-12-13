//! A table's or view's rows for the grid (F3): one query, read only as far
//! as the grid needs, and kept in a spool file so that it can scroll back.
//!
//! * The query runs on a connection of its own, without shared locks where
//!   the database allows (see `GridIsolation`).
//! * Rows are read up to [`READ_AHEAD`] past the last one asked for, then
//!   the query waits (TDS pauses the server while the client doesn't read).
//! * A query no one asks anything of for a while is closed (it may hold a
//!   lock, memory, row versions); asked again, it is run again and the
//!   rows already spooled are skipped.
//! * Long values are cut on the server ([`CUT`] characters); `cell` reads
//!   one whole by the row's key, if the table has one.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::time::{Duration, Instant};

use xcmd_plugin_kit::{send, Failure, Job, Result};
use xcmd_protocol::json::{self, Json};
use xcmd_protocol::{code, GridColumn, Request, Response, RowValue, SortKey};

use crate::catalog::{Cell, Query, RowStream, Rows, Server};
use crate::connection::GridIsolation;

use crate::paths::quote;

/// Rows read past the last one asked for.
pub const READ_AHEAD: u64 = 10_000;
/// Characters of a long value sent with its row.
pub const CUT: usize = 1000;
/// Longest full value `cell` sends (characters).
pub const CELL_MAX: usize = 16 << 20;
/// A query not asked for rows this long is closed.
pub fn idle_close(isolation: GridIsolation) -> Duration {
    match isolation {
        GridIsolation::Auto => Duration::from_secs(10 * 60),
        GridIsolation::ReadCommitted => Duration::from_secs(2 * 60),
    }
}

/// How a column's values are read and shown.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub grid: GridColumn,
    /// What is selected: the value, then (for `cut`) its full size.
    exprs: Vec<String>,
    /// Long: cut to [`CUT`] characters; bytes per character of its size
    /// (0: unknown, cut when [`CUT`] characters came).
    cut: Option<u64>,
    /// The column as written in SQL (`[Name]`), and its type, to compare
    /// a key's value with.
    quoted: String,
    sql: String,
    /// A key column's value can be written as text and read back exactly.
    keyable: bool,
    /// The full value, for `cell`.
    full: String,
}

/// What reading a table's rows needs.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub columns: Vec<Column>,
    /// `[schema].[name]`.
    pub from: String,
    /// The columns of the key `cell` finds rows by (indexes into
    /// `columns`); empty: none.
    pub key: Vec<usize>,
}

/// How a column of base type `base` is read (`c` is it as written).
fn column(name: &str, base: &str, sql: &str, null: bool, max_length: i64, clr: bool) -> Column {
    let c = quote(name);
    let long = max_length == -1;
    let base = base.to_ascii_lowercase();
    // (kind, value expression, cut: bytes per char, sortable, keyable)
    let (kind, value, cut, sortable, keyable): (&str, String, Option<u64>, bool, bool) = match base.as_str() {
        "tinyint" | "smallint" | "int" | "bigint" => ("number", c.clone(), None, true, true),
        "real" | "float" => ("number", c.clone(), None, true, false),
        "decimal" | "numeric" | "money" | "smallmoney" => ("number", format!("CONVERT(nvarchar(64), {c})"), None, true, true),
        "bit" => ("bool", c.clone(), None, true, true),
        "date" | "time" | "datetime" | "datetime2" | "smalldatetime" | "datetimeoffset" => {
            ("date", format!("CONVERT(nvarchar(40), {c}, 126)"), None, true, true)
        }
        "char" | "varchar" if long => ("text", format!("LEFT({c}, {CUT})"), Some(1), true, false),
        "nchar" | "nvarchar" | "sysname" if long => ("text", format!("LEFT({c}, {CUT})"), Some(2), true, false),
        "char" | "varchar" | "nchar" | "nvarchar" | "sysname" => ("text", c.clone(), None, true, true),
        "text" => ("text", format!("LEFT(CAST({c} AS varchar(max)), {CUT})"), Some(1), false, false),
        "ntext" => ("text", format!("LEFT(CAST({c} AS nvarchar(max)), {CUT})"), Some(2), false, false),
        "xml" => ("text", format!("LEFT(CAST({c} AS nvarchar(max)), {CUT})"), Some(0), false, false),
        "uniqueidentifier" => ("text", format!("CONVERT(nvarchar(36), {c})"), None, true, true),
        "sql_variant" => ("text", format!("CONVERT(nvarchar(4000), {c})"), None, true, false),
        "binary" | "varbinary" | "image" | "timestamp" | "rowversion" => {
            let sortable = base != "image";
            let short = !long && base != "image";
            if short {
                ("binary", format!("CONVERT(varchar(max), {c}, 1)"), None, sortable, false)
            } else {
                ("binary", format!("CONVERT(varchar(max), SUBSTRING(CAST({c} AS varbinary(max)), 1, {CUT}), 1)"), Some(1), sortable, false)
            }
        }
        "geometry" | "geography" => ("text", format!("LEFT({c}.STAsText(), {CUT})"), Some(0), false, false),
        "hierarchyid" => ("text", format!("{c}.ToString()"), None, true, false),
        _ if clr => ("text", format!("LEFT({c}.ToString(), {CUT})"), Some(0), false, false),
        _ => ("text", format!("CONVERT(nvarchar(4000), {c})"), None, false, false),
    };
    let mut exprs = vec![value];
    if cut.is_some() {
        exprs.push(format!("DATALENGTH({c})"));
    }
    let full = match kind {
        "binary" => format!("CONVERT(varchar(max), CAST({c} AS varbinary(max)), 1)"),
        _ if matches!(base.as_str(), "geometry" | "geography") => format!("{c}.STAsText()"),
        _ if clr || base == "hierarchyid" => format!("{c}.ToString()"),
        _ => format!("CAST({c} AS nvarchar(max))"),
    };
    Column {
        grid: GridColumn { name: name.to_owned(), kind: kind.to_owned(), sql: sql.to_owned(), null, key: false, sortable },
        exprs,
        cut,
        quoted: c,
        sql: sql.to_owned(),
        keyable,
        full,
    }
}

/// The names in a list of bracketed names (`[Id], [Name] DESC`).
fn bracketed(list: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut chars = list.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '[' {
            continue;
        }
        let mut name = String::new();
        while let Some(c) = chars.next() {
            if c == ']' {
                if chars.peek() == Some(&']') {
                    chars.next();
                    name.push(']');
                } else {
                    break;
                }
            } else {
                name.push(c);
            }
        }
        names.push(name);
    }
    names
}

impl Plan {
    /// From the rows of `Query::GridColumns` and of the Indexes part (see
    /// `catalog::part_sql`): the key is the primary key, else a unique
    /// index (not filtered or disabled) whose columns are all NOT NULL,
    /// else any such, the fewest columns first; only if each of its
    /// columns can be written as text and read back.
    pub fn new(from: String, columns: &Rows, indexes: &Rows) -> Plan {
        let text = |r: &Vec<Cell>, i: usize| r.get(i).and_then(Cell::text).map(str::to_owned);
        let mut out: Vec<Column> = columns
            .iter()
            .filter_map(|r| {
                Some(column(
                    &text(r, 0)?,
                    &text(r, 1).unwrap_or_default(),
                    &text(r, 2).unwrap_or_default(),
                    r.get(3).is_some_and(Cell::flag),
                    r.get(4).and_then(Cell::int).unwrap_or(0),
                    r.get(5).is_some_and(Cell::flag),
                ))
            })
            .collect();
        let position = |name: &str| out.iter().position(|c| c.grid.name == name);
        let mut candidates: Vec<(bool, bool, usize, Vec<usize>)> = indexes
            .iter()
            .filter(|i| i.get(9).is_some_and(Cell::flag))
            .filter(|i| i.get(13).and_then(Cell::text).is_none())
            .filter(|i| !text(i, 3).unwrap_or_default().contains("disabled"))
            .filter_map(|i| {
                let names = bracketed(&text(i, 11)?);
                let key: Option<Vec<usize>> = names.iter().map(|n| position(n)).collect();
                let key = key.filter(|k| !k.is_empty())?;
                let primary = text(i, 4).as_deref() == Some("primary key");
                let not_null = key.iter().all(|&k| !out[k].grid.null);
                Some((!primary, !not_null, key.len(), key))
            })
            .filter(|(.., key)| key.iter().all(|&k| out[k].keyable))
            .collect();
        candidates.sort();
        let key = candidates.into_iter().next().map(|(.., key)| key).unwrap_or_default();
        for &k in &key {
            out[k].grid.key = true;
        }
        Plan { columns: out, from, key }
    }

    pub fn grid(&self) -> Vec<GridColumn> {
        self.columns.iter().map(|c| c.grid.clone()).collect()
    }

    /// The query: each column's expressions, then the key's values as text.
    pub fn sql(&self, sort: &[SortKey], isolation: &str) -> Result<String> {
        let mut select: Vec<String> = self.columns.iter().flat_map(|c| c.exprs.iter().cloned()).collect();
        for &k in &self.key {
            let c = &self.columns[k];
            select.push(match c.grid.kind.as_str() {
                "date" => format!("CONVERT(nvarchar(40), {}, 126)", c.quoted),
                _ => format!("CONVERT(nvarchar(4000), {})", c.quoted),
            });
        }
        let mut order = Vec::new();
        for key in sort {
            let column = self
                .columns
                .iter()
                .find(|c| c.grid.name == key.column)
                .ok_or_else(|| Failure::new(code::INVALID_VALUE, format!("There's no column {}", key.column)))?;
            if !column.grid.sortable {
                return Err(Failure::new(code::INVALID_VALUE, format!("{} ({}) can't be sorted by", key.column, column.sql)));
            }
            order.push(format!("{}{}", column.quoted, if key.desc { " DESC" } else { "" }));
        }
        let order = if order.is_empty() { String::new() } else { format!(" ORDER BY {}", order.join(", ")) };
        Ok(format!("SET TRANSACTION ISOLATION LEVEL {isolation};\nSELECT {} FROM {}{order}", select.join(", "), self.from))
    }

    /// A row's values, and its key's (as text).
    pub fn row(&self, cells: &[Cell]) -> (Vec<RowValue>, Vec<String>) {
        let mut at = 0;
        let mut values = Vec::with_capacity(self.columns.len());
        for c in &self.columns {
            let value = cells.get(at).cloned().unwrap_or(Cell::Null);
            at += c.exprs.len();
            let size = if c.cut.is_some() { cells.get(at - 1).and_then(Cell::int) } else { None };
            values.push(match (value, c.cut) {
                (Cell::Text(text), Some(per_char)) => {
                    let chars = text.chars().count() as u64;
                    let full = size.unwrap_or(0) as u64;
                    let was_cut = match per_char {
                        0 => chars >= CUT as u64,
                        _ => full > chars * per_char && chars >= CUT as u64 || c.grid.kind == "binary" && full > CUT as u64,
                    };
                    if was_cut { RowValue::Cut { text, len: full } } else { RowValue::Text(text) }
                }
                (Cell::Null, _) => RowValue::Null,
                (Cell::Int(i), _) => RowValue::Int(i),
                (Cell::Float(f), _) => RowValue::Float(f),
                (Cell::Bool(b), _) => RowValue::Bool(b),
                (Cell::Text(t), None) => RowValue::Text(t),
            });
        }
        let key = cells[at.min(cells.len())..].iter().map(|c| c.text().unwrap_or_default().to_owned()).collect();
        (values, key)
    }

    /// The query for one value of the row with key values `key`.
    pub fn cell_sql(&self, column: &str, key: &[String]) -> Result<(String, Vec<String>)> {
        let c = self
            .columns
            .iter()
            .find(|c| c.grid.name == column)
            .ok_or_else(|| Failure::new(code::INVALID_VALUE, format!("There's no column {column}")))?;
        if self.key.is_empty() || key.len() != self.key.len() {
            return Err(Failure::new(code::UNSUPPORTED, "The table has no key to find the row by, so only the start of the value can be shown"));
        }
        let filter: Vec<String> = self
            .key
            .iter()
            .enumerate()
            .map(|(i, &k)| format!("{} = CAST(@P{} AS {})", self.columns[k].quoted, i + 1, self.columns[k].sql))
            .collect();
        Ok((format!("SELECT {} FROM {} WHERE {}", c.full, self.from, filter.join(" AND ")), key.to_vec()))
    }
}

/// The isolation level for reading rows, and the note shown for it.
pub fn isolation(setting: GridIsolation, flags: &Rows) -> (&'static str, Option<String>) {
    let flag = |i: usize| flags.first().and_then(|r| r.get(i)).is_some_and(Cell::flag);
    match setting {
        GridIsolation::ReadCommitted => ("READ COMMITTED", None),
        GridIsolation::Auto if flag(0) => ("READ COMMITTED", None),
        GridIsolation::Auto if flag(1) => ("SNAPSHOT", None),
        GridIsolation::Auto => ("READ UNCOMMITTED", Some("Dirty read".into())),
    }
}

/// Rows read so far, in a temporary file: one JSON array per line (the
/// values, then the key's), and where each starts.
struct Spool {
    path: std::path::PathBuf,
    file: std::fs::File,
    starts: Vec<u64>,
    end: u64,
}

impl Spool {
    fn new() -> Result<Spool> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!("xcmd-mssql-rows-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
        Ok(Spool { path, file, starts: Vec::new(), end: 0 })
    }

    fn len(&self) -> u64 {
        self.starts.len() as u64
    }

    fn push(&mut self, values: Vec<RowValue>, key: Vec<String>) -> Result<()> {
        let row = Json::Arr(values.iter().map(RowValue::to_json).chain(key.into_iter().map(Json::Str)).collect());
        let mut line = String::new();
        row.write_to(&mut line);
        line.push('\n');
        self.file.seek(SeekFrom::Start(self.end))?;
        self.file.write_all(line.as_bytes())?;
        self.starts.push(self.end);
        self.end += line.len() as u64;
        Ok(())
    }

    /// Rows `from..to` (as many as there are), each its values and key.
    fn read(&mut self, from: u64, to: u64, columns: usize) -> Result<Vec<(Vec<RowValue>, Vec<String>)>> {
        let to = to.min(self.len());
        if from >= to {
            return Ok(Vec::new());
        }
        self.file.seek(SeekFrom::Start(self.starts[from as usize]))?;
        let mut reader = BufReader::new(&mut self.file);
        let mut rows = Vec::new();
        let mut line = String::new();
        for _ in from..to {
            line.clear();
            reader.read_line(&mut line)?;
            let row = json::parse(line.trim_end()).map_err(|e| Failure::new("spool", e))?;
            let items = row.as_array().unwrap_or_default();
            let values = items.iter().take(columns).map(RowValue::from_json).collect();
            let key = items.iter().skip(columns).map(|v| v.as_str().unwrap_or_default().to_owned()).collect();
            rows.push((values, key));
        }
        Ok(rows)
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A fetch waiting for its rows.
struct Fetch {
    id: u64,
    offset: u64,
    limit: u64,
    to_end: bool,
}

/// Where an open table is.
pub struct Table {
    pub conn: String,
    pub db: String,
    pub plan: Plan,
    pub sql: String,
    /// Not asked for rows this long, its query is closed (see [`idle_close`]).
    pub idle: Duration,
}

/// Serves an open table until it is cancelled (the grid closed): fetches
/// of its rows by position, reading as far as they need and a little
/// more, and full values of cells.
pub async fn serve<S: Server>(server: &S, mut job: Job, table: Table) -> Result<()> {
    let id = job.id;
    let mut commands = job.commands.take().ok_or_else(|| Failure::new(code::UNSUPPORTED, "Not a session"))?;
    let columns = table.plan.columns.len();
    let mut spool = Spool::new()?;
    let mut source: Option<RowStream> = Some(server.stream(&mut job, &table.conn, &table.db, table.sql.clone()).await?);
    // Rows to read past (after reopening, those spooled already).
    let mut skip = 0u64;
    let mut complete = false;
    let mut sorting = true;
    let mut reopened = false;
    let mut wanted = READ_AHEAD;
    let mut waiting: VecDeque<Fetch> = VecDeque::new();
    let mut asked = Instant::now();
    let idle = table.idle;
    let mut shown: Option<(u64, bool, bool, bool)> = None;
    let mut shown_at = Instant::now();
    loop {
        // Fetches whose rows are there (or all there are).
        while let Some(f) = waiting.front() {
            let ready = complete || (!f.to_end && spool.len() >= f.offset + f.limit);
            if !ready {
                break;
            }
            // To the end: once there, its rows from `offset` (limit 0: none,
            // only that it is done).
            let f = waiting.pop_front().unwrap();
            let rows = spool.read(f.offset, f.offset.saturating_add(f.limit), columns)?;
            send(Response::Rows { id: f.id, offset: f.offset, rows: rows.into_iter().map(|(v, _)| v).collect() });
            send(Response::Done { id: f.id, path: None, parent: None, name: None });
        }
        let reading = source.is_some() && !complete && spool.len() < wanted;
        // How far it got: while reading at most ten times a second; at
        // once when anything else changes, and when reading pauses.
        let now = (spool.len(), complete, sorting, reopened);
        let changed = shown.is_none_or(|(_, c, s, r)| (c, s, r) != (complete, sorting, reopened));
        if shown != Some(now) && (changed || !reading || shown_at.elapsed() >= Duration::from_millis(100)) {
            send(Response::RowsStatus { id, read: spool.len(), complete, sorting, reopened });
            shown = Some(now);
            shown_at = Instant::now();
        }
        let close_at = tokio::time::Instant::from_std(asked + idle);
        tokio::select! {
            command = commands.recv() => match command {
                None => return Ok(()),
                Some(Request::RowsFetch { id: fetch, offset, limit, to_end, .. }) => {
                    asked = Instant::now();
                    wanted = if to_end { u64::MAX } else { wanted.max(offset.saturating_add(limit).saturating_add(READ_AHEAD)) };
                    if source.is_none() && !complete && spool.len() < wanted {
                        source = Some(server.stream(&mut job, &table.conn, &table.db, table.sql.clone()).await?);
                        skip = spool.len();
                        reopened = true;
                    }
                    waiting.push_back(Fetch { id: fetch, offset, limit, to_end });
                }
                Some(Request::Cell { id: cell, row, column, .. }) => {
                    asked = Instant::now();
                    let answer = match spool.read(row, row + 1, columns)?.pop() {
                        None => Err(Failure::new(code::NOT_FOUND, format!("Row {row} hasn't been read"))),
                        Some((_, key)) => full_value(server, &mut job, &table, &column, &key).await,
                    };
                    match answer {
                        Ok((text, binary, cut)) => {
                            send(Response::CellValue { id: cell, text, binary, cut });
                            send(Response::Done { id: cell, path: None, parent: None, name: None });
                        }
                        Err(e) => send(e.response(cell)),
                    }
                }
                // A fetch stopped (Esc while reading to the end).
                Some(Request::Cancel { target, .. }) => {
                    if let Some(i) = waiting.iter().position(|f| f.id == target) {
                        let f = waiting.remove(i).unwrap();
                        if f.to_end && !waiting.iter().any(|f| f.to_end) {
                            wanted = spool.len().saturating_add(READ_AHEAD);
                        }
                        send(Failure::cancelled().response(target));
                    }
                }
                Some(other) => send(Failure::new(code::UNSUPPORTED, "Not for an open table").response(other.id())),
            },
            row = async { source.as_mut().unwrap().recv().await }, if reading => match row {
                Some(Ok(cells)) => {
                    sorting = false;
                    if skip > 0 {
                        skip -= 1;
                    } else {
                        let (values, key) = table.plan.row(&cells);
                        spool.push(values, key)?;
                    }
                }
                Some(Err(e)) => {
                    for f in waiting.drain(..) {
                        send(e.clone().response(f.id));
                    }
                    return Err(e);
                }
                None => {
                    complete = true;
                    sorting = false;
                    source = None;
                }
            },
            // Idle: closed (it may hold a lock, memory, row versions).
            _ = tokio::time::sleep_until(close_at), if source.is_some() && !complete && waiting.is_empty() => {
                source = None;
            }
            _ = job.cancelled() => {
                for f in waiting.drain(..) {
                    send(Failure::cancelled().response(f.id));
                }
                return Err(Failure::cancelled());
            }
        }
    }
}

/// The full value of `column` in the row with key values `key`: its text,
/// whether it is binary (hex), whether it was cut at [`CELL_MAX`].
async fn full_value<S: Server>(server: &S, job: &mut Job, table: &Table, column: &str, key: &[String]) -> Result<(String, bool, bool)> {
    let (sql, params) = table.plan.cell_sql(column, key)?;
    let rows = server.query(job, &table.conn, Some(&table.db), &Query::Raw { sql, params }).await?;
    let binary = table.plan.columns.iter().any(|c| c.grid.name == column && c.grid.kind == "binary");
    let text = match rows.first().and_then(|r| r.first()) {
        Some(Cell::Text(t)) => t.clone(),
        Some(Cell::Null) => String::new(),
        Some(other) => format!("{other:?}"),
        None => return Err(Failure::new(code::NOT_FOUND, "The row is gone (changed meanwhile?)")),
    };
    let cut = text.chars().count() > CELL_MAX;
    let text = if cut { text.chars().take(CELL_MAX).collect() } else { text };
    Ok((text, binary, cut))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    /// name, base, written, nullable, max length, clr
    fn col(name: &str, base: &str, sql: &str, null: bool, max: i64) -> Vec<Cell> {
        vec![t(name), t(base), t(sql), Cell::Bool(null), Cell::Int(max), Cell::Bool(false)]
    }

    /// An Indexes row: name, type, unique text, unique, quoted key, filter.
    fn index(name: &str, kind: &str, unique: &str, is_unique: bool, key: &str, filter: Option<&str>) -> Vec<Cell> {
        vec![
            Cell::Null, t(name), Cell::Bool(false), t(kind), t(unique), Cell::Null, Cell::Null, Cell::Int(0), Cell::Int(2),
            Cell::Bool(is_unique), Cell::Bool(false), t(key), Cell::Null, filter.map_or(Cell::Null, t),
        ]
    }

    fn columns() -> Rows {
        vec![
            col("Id", "int", "int", false, 4),
            col("Email", "nvarchar", "nvarchar(200)", true, 400),
            col("Notes", "nvarchar", "nvarchar(max)", true, -1),
            col("Photo", "varbinary", "varbinary(max)", true, -1),
            col("Born", "date", "date", true, 3),
            col("Doc", "xml", "xml", true, -1),
        ]
    }

    #[test]
    fn the_key_is_the_primary_key_else_the_best_unique_index() {
        let pk = index("PK", "clustered", "primary key", true, "[Id]", None);
        let email = index("UQ_Email", "nonclustered", "unique", true, "[Email]", None);
        let plan = Plan::new("[dbo].[T]".into(), &columns(), &[email.clone(), pk.clone()].into());
        assert_eq!(plan.key, [0]);
        assert!(plan.columns[0].grid.key && !plan.columns[1].grid.key);
        // Without it: the nullable unique index will do.
        assert_eq!(Plan::new("t".into(), &columns(), &vec![email.clone()]).key, [1]);
        // Filtered, disabled, not unique, or on a column that can't be
        // written as text: none.
        let filtered = index("UQ", "nonclustered", "unique", true, "[Id]", Some("([Id]>(0))"));
        let disabled = index("UQ", "nonclustered (disabled)", "unique", true, "[Id]", None);
        let plain = index("IX", "nonclustered", "", false, "[Id]", None);
        let notes = index("UQ", "nonclustered", "unique", true, "[Photo]", None);
        assert!(Plan::new("t".into(), &columns(), &vec![filtered, disabled, plain, notes]).key.is_empty());
        assert_eq!(bracketed("[a]]b], [c] DESC"), ["a]b", "c"]);
    }

    #[test]
    fn long_values_are_cut_on_the_server_and_marked() {
        let plan = Plan::new("[dbo].[T]".into(), &columns(), &vec![index("PK", "clustered", "primary key", true, "[Id]", None)]);
        let sql = plan.sql(&[SortKey { column: "Email".into(), desc: true }], "SNAPSHOT").unwrap();
        assert_eq!(
            sql,
            "SET TRANSACTION ISOLATION LEVEL SNAPSHOT;\nSELECT [Id], [Email], LEFT([Notes], 1000), DATALENGTH([Notes]), \
CONVERT(varchar(max), SUBSTRING(CAST([Photo] AS varbinary(max)), 1, 1000), 1), DATALENGTH([Photo]), CONVERT(nvarchar(40), [Born], 126), \
LEFT(CAST([Doc] AS nvarchar(max)), 1000), DATALENGTH([Doc]), CONVERT(nvarchar(4000), [Id]) FROM [dbo].[T] ORDER BY [Email] DESC"
        );
        assert!(plan.sql(&[SortKey { column: "Doc".into(), desc: false }], "SNAPSHOT").is_err(), "xml can't be sorted by");
        assert!(plan.sql(&[SortKey { column: "Nope".into(), desc: false }], "SNAPSHOT").is_err());
        let long = "x".repeat(CUT);
        let (values, key) = plan.row(&[
            Cell::Int(7),
            t("a@b"),
            t(&long),
            Cell::Int(5000),
            t("0x89504E47"),
            Cell::Int(4),
            t("2001-02-03"),
            t("<a/>"),
            Cell::Int(8),
            t("7"),
        ]);
        assert_eq!(values[0], RowValue::Int(7));
        assert_eq!(values[2], RowValue::Cut { text: long, len: 5000 });
        assert_eq!(values[3], RowValue::Text("0x89504E47".into()), "short binary: whole");
        assert_eq!(values[5], RowValue::Text("<a/>".into()));
        assert_eq!(key, ["7"]);
        let (sql, params) = plan.cell_sql("Notes", &key).unwrap();
        assert_eq!(sql, "SELECT CAST([Notes] AS nvarchar(max)) FROM [dbo].[T] WHERE [Id] = CAST(@P1 AS int)");
        assert_eq!(params, ["7"]);
        let keyless = Plan::new("t".into(), &columns(), &vec![]);
        assert!(keyless.cell_sql("Notes", &[]).is_err());
    }

    #[test]
    fn reading_without_locks_where_the_database_allows() {
        let flags = |rcsi: bool, snapshot: bool| vec![vec![Cell::Bool(rcsi), Cell::Bool(snapshot)]];
        assert_eq!(isolation(GridIsolation::Auto, &flags(true, true)), ("READ COMMITTED", None));
        assert_eq!(isolation(GridIsolation::Auto, &flags(false, true)), ("SNAPSHOT", None));
        assert_eq!(isolation(GridIsolation::Auto, &flags(false, false)), ("READ UNCOMMITTED", Some("Dirty read".into())));
        assert_eq!(isolation(GridIsolation::ReadCommitted, &flags(false, false)), ("READ COMMITTED", None));
    }

    #[test]
    fn the_spool_gives_back_what_it_kept() {
        let mut spool = Spool::new().unwrap();
        for i in 0..5 {
            spool.push(vec![RowValue::Int(i), RowValue::Text(format!("r{i}\nline"))], vec![i.to_string()]).unwrap();
        }
        let rows = spool.read(2, 10, 2).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], (vec![RowValue::Int(2), RowValue::Text("r2\nline".into())], vec!["2".to_owned()]));
        assert!(spool.read(5, 6, 2).unwrap().is_empty());
        let path = spool.path.clone();
        drop(spool);
        assert!(!path.exists());
    }
}
