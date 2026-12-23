//! A table's or view's rows for the grid (F3): one query, read only as far
//! as the grid needs, and kept in a spool file so that it can scroll back.
//!
//! * Rows are read up to [`READ_AHEAD`] past the last one asked for, then
//!   the query waits (the server pauses while the client doesn't read).
//! * A query no one asks anything of for a while is closed (it may hold a
//!   lock, memory, row versions); asked again, it is run again and the
//!   rows already spooled are skipped.
//! * `cell` reads one value whole, by the row's key (kept in the spool).
//!
//! What the query is, and how its rows become values, is the plugin's
//! [`Source`].

use std::collections::VecDeque;
use std::future::Future;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use xcmd_protocol::json::{self, Json};
use xcmd_protocol::{code, Request, Response, RowValue};

use crate::{send, Failure, Job, Result};

/// Rows read past the last one asked for.
pub const READ_AHEAD: u64 = 10_000;
/// Longest full value `cell` sends (characters).
pub const CELL_MAX: usize = 16 << 20;

/// A whole value of a cell: its text (hex for binary), and whether it was
/// cut at [`CELL_MAX`].
pub struct Full {
    pub text: String,
    pub binary: bool,
    pub cut: bool,
}

impl Full {
    /// `text`, cut at [`CELL_MAX`] characters.
    pub fn new(text: String, binary: bool) -> Self {
        let cut = text.chars().count() > CELL_MAX;
        let text = if cut { text.chars().take(CELL_MAX).collect() } else { text };
        Self { text, binary, cut }
    }
}

/// An open table's query, as the plugin runs it.
pub trait Source: Sync {
    /// A row as the query sends it.
    type Row: Send;

    /// Runs the query (again), on a connection of its own; its rows as they
    /// are read. Dropping the receiver stops it.
    fn open(&self, job: &mut Job) -> impl Future<Output = Result<mpsc::Receiver<Result<Self::Row>>>> + Send;

    /// A row's values (as many as the grid's columns), and its key's values
    /// (as text) to find it again.
    fn row(&self, row: Self::Row) -> (Vec<RowValue>, Vec<String>);

    /// The whole value of `column` in the row with key values `key`.
    fn cell(&self, job: &mut Job, column: &str, key: &[String]) -> impl Future<Output = Result<Full>> + Send;
}

/// Rows read so far, in a temporary file: one JSON array per line (the
/// values, then the key's), and where each starts.
pub(crate) struct Spool {
    path: std::path::PathBuf,
    file: std::fs::File,
    starts: Vec<u64>,
    end: u64,
}

impl Spool {
    pub(crate) fn new() -> Result<Spool> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!("xcmd-rows-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
        Ok(Spool { path, file, starts: Vec::new(), end: 0 })
    }

    fn len(&self) -> u64 {
        self.starts.len() as u64
    }

    pub(crate) fn push(&mut self, values: Vec<RowValue>, key: Vec<String>) -> Result<()> {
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
    pub(crate) fn read(&mut self, from: u64, to: u64, columns: usize) -> Result<Vec<(Vec<RowValue>, Vec<String>)>> {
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

/// Serves an open table of `columns` columns until it is cancelled (the
/// grid closed): fetches of its rows by position, reading as far as they
/// need and a little more, and full values of cells. Its query is closed
/// when not asked for rows for `idle`.
pub async fn serve<S: Source>(source: &S, mut job: Job, columns: usize, idle: Duration) -> Result<()> {
    let id = job.id;
    let mut commands = job.commands.take().ok_or_else(|| Failure::new(code::UNSUPPORTED, "Not a session"))?;
    let mut spool = Spool::new()?;
    let mut rows: Option<mpsc::Receiver<Result<S::Row>>> = Some(source.open(&mut job).await?);
    // Rows to read past (after reopening, those spooled already).
    let mut skip = 0u64;
    let mut complete = false;
    let mut sorting = true;
    let mut reopened = false;
    let mut wanted = READ_AHEAD;
    let mut waiting: VecDeque<Fetch> = VecDeque::new();
    let mut asked = Instant::now();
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
            let read = spool.read(f.offset, f.offset.saturating_add(f.limit), columns)?;
            send(Response::Rows { id: f.id, offset: f.offset, rows: read.into_iter().map(|(v, _)| v).collect() });
            send(Response::Done { id: f.id, path: None, parent: None, name: None });
        }
        let reading = rows.is_some() && !complete && spool.len() < wanted;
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
                    if rows.is_none() && !complete && spool.len() < wanted {
                        rows = Some(source.open(&mut job).await?);
                        skip = spool.len();
                        reopened = true;
                    }
                    waiting.push_back(Fetch { id: fetch, offset, limit, to_end });
                }
                Some(Request::Cell { id: cell, row, column, .. }) => {
                    asked = Instant::now();
                    let answer = match spool.read(row, row + 1, columns)?.pop() {
                        None => Err(Failure::new(code::NOT_FOUND, format!("Row {row} hasn't been read"))),
                        Some((_, key)) => source.cell(&mut job, &column, &key).await,
                    };
                    match answer {
                        Ok(Full { text, binary, cut }) => {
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
            row = async { rows.as_mut().unwrap().recv().await }, if reading => match row {
                Some(Ok(row)) => {
                    sorting = false;
                    if skip > 0 {
                        skip -= 1;
                    } else {
                        let (values, key) = source.row(row);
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
                    rows = None;
                }
            },
            // Idle: closed (it may hold a lock, memory, row versions).
            _ = tokio::time::sleep_until(close_at), if rows.is_some() && !complete && waiting.is_empty() => {
                rows = None;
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

#[cfg(test)]
mod tests {
    use super::*;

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
