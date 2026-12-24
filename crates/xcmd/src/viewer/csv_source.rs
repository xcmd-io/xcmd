use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;

use eframe::egui;
use rusqlite::{params, Connection};
use tempfile::NamedTempFile;
use xcmd_core::view::csv::{self, Reader, Separator};
use xcmd_core::view::encoding::Encoding;
use xcmd_core::view::loader::{FileState, FileView};
use xcmd_core::view::source::{ByteSource, MemSource, SeekableSource};
use xcmd_protocol::{GridColumn, Request, Response, RowValue, SortKey};

use crate::grid::{GridReplies, GridSource};

const CHECKPOINT: u64 = 256;
const MAX_CHECKPOINTS: usize = 131_072;
const CSV_PAGE_SIZE: u64 = 16;
const PREVIEW_CHARS: usize = 300;
const ROW_PREVIEW_BYTES: usize = 16 * 1024;
const MEMORY_SORT_FILE_LIMIT: u64 = 4 * 1024 * 1024;
const MEMORY_SORT_INDEX_LIMIT: usize = 16 * 1024 * 1024;

struct Source(Box<dyn ByteSource>);

impl ByteSource for Source {
    fn len(&self) -> u64 {
        self.0.len()
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read_at(offset, buf)
    }
}

struct Replies {
    receiver: Receiver<Response>,
    cancelled: Arc<AtomicBool>,
    id: u64,
    finished: bool,
}

impl GridReplies for Replies {
    fn next(&mut self) -> Option<Response> {
        match self.receiver.try_recv() {
            Ok(response) => {
                self.finished = matches!(response, Response::Done { .. } | Response::Error { .. });
                Some(response)
            }
            Err(TryRecvError::Disconnected) if !self.finished => {
                self.finished = true;
                Some(Response::Error { id: self.id, message: "CSV reader stopped unexpectedly".into(), code: None })
            }
            Err(_) => None,
        }
    }
}

impl Drop for Replies {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

struct Work {
    request: Request,
    replies: Sender<Response>,
    cancelled: Arc<AtomicBool>,
}

pub(super) struct CsvSource {
    view: Arc<FileView>,
    encoding: Encoding,
    bom: usize,
    selected: Option<Separator>,
    pub separator: Arc<Mutex<Option<Separator>>>,
    ctx: egui::Context,
    next: AtomicU64,
    worker: Mutex<Option<Sender<Work>>>,
}

impl CsvSource {
    pub fn new(view: Arc<FileView>, encoding: Encoding, bom: usize, selected: Option<Separator>, ctx: egui::Context) -> Self {
        Self { view, encoding, bom, selected, separator: Arc::new(Mutex::new(None)), ctx, next: AtomicU64::new(1), worker: Mutex::new(None) }
    }
}

impl GridSource for CsvSource {
    fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    fn request(&self, request: &Request) -> io::Result<Box<dyn GridReplies>> {
        let (tx, rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        if let Request::RowsOpen { id, sort, .. } = request {
            if !sort.is_empty() {
                send(&tx, &self.ctx, status(*id, 0, false, true));
            }
            let (work_tx, work_rx) = mpsc::channel();
            let view = self.view.clone();
            let encoding = self.encoding;
            let bom = self.bom;
            let selected = self.selected;
            let separator = self.separator.clone();
            let ctx = self.ctx.clone();
            let open_cancelled = cancelled.clone();
            let id = *id;
            let sort = sort.clone();
            thread::Builder::new().name("xcmd-csv-grid".into()).spawn(move || {
                if let Err(error) = run(view, encoding, bom, selected, separator, ctx.clone(), id, sort, work_rx, tx.clone(), open_cancelled.clone()) {
                    if !open_cancelled.load(Ordering::Acquire) {
                        send(&tx, &ctx, Response::Error { id, message: error.to_string(), code: None });
                    }
                }
            })?;
            *self.worker.lock().map_err(|_| io::Error::other("CSV worker lock poisoned"))? = Some(work_tx);
        } else {
            let worker = self.worker.lock().map_err(|_| io::Error::other("CSV worker lock poisoned"))?;
            let worker = worker.as_ref().ok_or_else(|| io::Error::other("CSV reader is not open"))?;
            worker
                .send(Work { request: request.clone(), replies: tx, cancelled: cancelled.clone() })
                .map_err(|_| io::Error::other("CSV reader stopped unexpectedly"))?;
        }
        Ok(Box::new(Replies { receiver: rx, cancelled, id: request.id(), finished: false }))
    }

    fn name(&self) -> &str {
        "CSV"
    }

    fn separator(&self) -> &str {
        std::path::MAIN_SEPARATOR_STR
    }

    fn column_key(&self, index: usize, _column: &GridColumn) -> String {
        index.to_string()
    }

    fn cache_pages(&self) -> usize {
        6
    }

    fn page_size(&self) -> u64 {
        CSV_PAGE_SIZE
    }

    fn sorting_label(&self) -> &str {
        "sorting…"
    }

    fn unavailable(&self) -> &'static str {
        "The CSV reader stopped"
    }

    fn unavailable_cell(&self) -> &'static str {
        "only its start: the CSV reader stopped"
    }

    fn missing_value(&self) -> Option<RowValue> {
        Some(RowValue::Text(String::new()))
    }

    fn copy_full_cell(&self) -> bool {
        true
    }
}

fn send(tx: &Sender<Response>, ctx: &egui::Context, response: Response) {
    if tx.send(response).is_ok() {
        ctx.request_repaint();
    }
}

fn interrupted(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "CSV operation cancelled"))
    } else {
        Ok(())
    }
}

fn sqlite(error: rusqlite::Error) -> io::Error {
    io::Error::other(format!("CSV sort index: {error}"))
}

fn schema(id: u64, header: &[String], columns: usize, estimate: Option<u64>) -> Response {
    let columns = (0..columns)
        .map(|i| GridColumn {
            name: header
                .get(i)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(500).map(|c| if c.is_control() { ' ' } else { c }).collect())
                .unwrap_or_else(|| format!("Column {}", i + 1)),
            kind: "text".into(),
            sql: "CSV text".into(),
            null: false,
            key: false,
            sortable: true,
        })
        .collect();
    Response::Schema { id, columns, rows_estimate: estimate, cells: true, note: None }
}

fn status(id: u64, read: u64, complete: bool, sorting: bool) -> Response {
    Response::RowsStatus { id, read, complete, sorting, reopened: false }
}

fn done(id: u64) -> Response {
    Response::Done { id, path: None, parent: None, name: None }
}

fn preview(record: Vec<String>) -> Vec<RowValue> {
    let mut budget = ROW_PREVIEW_BYTES;
    record
        .into_iter()
        .map(|value| {
            let mut end = 0;
            for ch in value.chars().take(PREVIEW_CHARS) {
                let next = end + ch.len_utf8();
                if next > budget {
                    break;
                }
                end = next;
            }
            budget -= end;
            if end == value.len() {
                RowValue::Text(value)
            } else {
                RowValue::Cut { text: value[..end].to_owned(), len: value.len() as u64 }
            }
        })
        .collect()
}

// Prefix each byte and terminate each field so blob ordering preserves text
// and field boundaries. Inverting the bytes reverses that field's order.
fn sort_key(record: &[String], keys: &[(usize, bool)]) -> Vec<u8> {
    let mut result = Vec::new();
    for &(column, descending) in keys {
        let field = record.get(column).map_or("", String::as_str);
        for byte in field.bytes() {
            result.push(if descending { !1 } else { 1 });
            result.push(if descending { !byte } else { byte });
        }
        result.push(if descending { !0 } else { 0 });
    }
    result
}

enum Sorted {
    Memory(Vec<u64>),
    Disk { connection: Connection, _file: NamedTempFile },
}

struct CsvReader {
    reader: Reader<SeekableSource<Source>>,
    size: u64,
    checkpoints: BTreeMap<u64, u64>,
    header: Vec<String>,
    columns: usize,
    read: u64,
    estimated: u64,
    total: Option<u64>,
    sorted: Option<Sorted>,
}

impl CsvReader {
    fn note_progress(&mut self, row: u64) -> io::Result<()> {
        if row >= self.read {
            self.read = row;
            let position = self.reader.position()?;
            let estimate = if position == 0 { 0 } else { ((row as u128 * self.size as u128) / position as u128).min(u64::MAX as u128) as u64 };
            self.estimated = estimate.max(row.saturating_add(1));
        }
        Ok(())
    }

    fn seek_row(&mut self, target: u64, cancelled: &AtomicBool) -> io::Result<u64> {
        let (&start, &offset) = self.checkpoints.range(..=target).next_back().expect("initial CSV checkpoint");
        self.reader.seek(offset)?;
        let mut row = start;
        while row < target {
            interrupted(cancelled)?;
            if self.reader.record()?.is_none() {
                self.total = Some(row);
                break;
            }
            row += 1;
            self.remember(row)?;
        }
        self.note_progress(row)?;
        Ok(row)
    }

    fn remember(&mut self, row: u64) -> io::Result<()> {
        if row.is_multiple_of(CHECKPOINT) && self.checkpoints.len() < MAX_CHECKPOINTS {
            self.checkpoints.insert(row, self.reader.position()?);
        }
        Ok(())
    }

    fn build_sort(&mut self, sort: &[SortKey], cancelled: Arc<AtomicBool>, open: &Sender<Response>, ctx: &egui::Context, id: u64) -> io::Result<()> {
        interrupted(&cancelled)?;
        let keys = sort
            .iter()
            .map(|key| {
                key.column.parse::<usize>().map(|index| (index, key.desc)).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid CSV sort column"))
            })
            .collect::<io::Result<Vec<_>>>()?;
        if self.size <= MEMORY_SORT_FILE_LIMIT && self.build_memory_sort(&keys, &cancelled, open, ctx, id)? {
            return Ok(());
        }
        self.build_disk_sort(&keys, cancelled, open, ctx, id)
    }

    fn build_memory_sort(
        &mut self, keys: &[(usize, bool)], cancelled: &AtomicBool, open: &Sender<Response>, ctx: &egui::Context, id: u64,
    ) -> io::Result<bool> {
        self.seek_row(0, cancelled)?;
        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        let mut key_bytes = 0usize;
        loop {
            interrupted(cancelled)?;
            let offset = self.reader.position()?;
            let Some(record) = self.reader.record()? else { break };
            self.columns = self.columns.max(record.len());
            let key = sort_key(&record, keys);
            key_bytes = key_bytes.saturating_add(key.capacity());
            entries.push((key, offset));
            let allocated = entries.capacity().saturating_mul(std::mem::size_of::<(Vec<u8>, u64)>()).saturating_add(key_bytes);
            if allocated > MEMORY_SORT_INDEX_LIMIT {
                send(open, ctx, status(id, 0, false, true));
                return Ok(false);
            }
            if entries.len().is_multiple_of(1024) {
                send(open, ctx, status(id, entries.len() as u64, false, true));
            }
        }
        interrupted(cancelled)?;
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        interrupted(cancelled)?;
        let offsets: Vec<u64> = entries.into_iter().map(|(_, offset)| offset).collect();
        self.read = offsets.len() as u64;
        self.total = Some(self.read);
        self.sorted = Some(Sorted::Memory(offsets));
        Ok(true)
    }

    fn build_disk_sort(
        &mut self, keys: &[(usize, bool)], cancelled: Arc<AtomicBool>, open: &Sender<Response>, ctx: &egui::Context, id: u64,
    ) -> io::Result<()> {
        let file = NamedTempFile::new()?;
        let mut connection = Connection::open(file.path()).map_err(sqlite)?;
        connection
            .execute_batch(
                "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA temp_store=FILE; PRAGMA cache_size=-2048; \
            CREATE TABLE unsorted (ordinal INTEGER PRIMARY KEY, key BLOB NOT NULL, offset INTEGER NOT NULL); \
            CREATE TABLE sorted (ordinal INTEGER PRIMARY KEY, offset INTEGER NOT NULL);",
            )
            .map_err(sqlite)?;
        let stop = cancelled.clone();
        connection.progress_handler(1000, Some(move || stop.load(Ordering::Acquire))).map_err(sqlite)?;
        self.seek_row(0, &cancelled)?;
        let transaction = connection.transaction().map_err(sqlite)?;
        let mut row = 0u64;
        {
            let mut insert = transaction.prepare_cached("INSERT INTO unsorted (ordinal, key, offset) VALUES (?1, ?2, ?3)").map_err(sqlite)?;
            loop {
                interrupted(&cancelled)?;
                let offset = self.reader.position()?;
                let Some(record) = self.reader.record()? else { break };
                self.columns = self.columns.max(record.len());
                let ordinal = i64::try_from(row).map_err(|_| io::Error::other("CSV has too many rows to sort"))?;
                let offset = i64::try_from(offset).map_err(|_| io::Error::other("CSV is too large to sort"))?;
                insert.execute(params![ordinal, sort_key(&record, keys), offset]).map_err(sqlite)?;
                row += 1;
                if row.is_multiple_of(1024) {
                    send(open, ctx, status(id, row, false, true));
                }
            }
        }
        transaction.commit().map_err(sqlite)?;
        interrupted(&cancelled)?;
        connection
            .execute_batch(
                "INSERT INTO sorted (offset) SELECT offset FROM unsorted ORDER BY key, ordinal; \
            DROP TABLE unsorted;",
            )
            .map_err(sqlite)?;
        interrupted(&cancelled)?;
        self.total = Some(row);
        self.read = row;
        self.sorted = Some(Sorted::Disk { connection, _file: file });
        Ok(())
    }

    fn offsets(&self, start: u64, count: u64) -> io::Result<Vec<u64>> {
        let Some(sorted) = &self.sorted else { return Ok(Vec::new()) };
        let ordinal = start.checked_add(1).and_then(|start| i64::try_from(start).ok()).ok_or_else(|| io::Error::other("CSV row offset is too large"))?;
        let limit = i64::try_from(count).map_err(|_| io::Error::other("CSV page is too large"))?;
        match sorted {
            Sorted::Memory(offsets) => {
                if start >= offsets.len() as u64 {
                    return Ok(Vec::new());
                }
                let first = usize::try_from(start).map_err(|_| io::Error::other("CSV row offset is too large"))?;
                let count = usize::try_from(count.min(offsets.len() as u64)).map_err(|_| io::Error::other("CSV page is too large"))?;
                Ok(offsets[first..first.saturating_add(count).min(offsets.len())].to_vec())
            }
            Sorted::Disk { connection, .. } => {
                let mut query = connection.prepare_cached("SELECT offset FROM sorted WHERE ordinal >= ?1 ORDER BY ordinal LIMIT ?2").map_err(sqlite)?;
                let rows = query.query_map(params![ordinal, limit], |r| r.get::<_, i64>(0)).map_err(sqlite)?;
                rows.map(|row| row.map_err(sqlite).and_then(|offset| u64::try_from(offset).map_err(|_| io::Error::other("Invalid CSV sort offset")))).collect()
            }
        }
    }

    fn page(&mut self, start: u64, count: u64, cancelled: &AtomicBool) -> io::Result<Vec<Vec<RowValue>>> {
        let mut rows = Vec::new();
        if self.sorted.is_some() {
            let mut offsets: Vec<_> = self.offsets(start, count)?.into_iter().enumerate().collect();
            offsets.sort_unstable_by_key(|&(_, offset)| offset);
            let mut sorted_rows = Vec::with_capacity(offsets.len());
            for (index, offset) in offsets {
                interrupted(cancelled)?;
                self.reader.seek(offset)?;
                let record = self.reader.record()?.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "CSV changed while sorting"))?;
                sorted_rows.push((index, preview(record)));
            }
            sorted_rows.sort_unstable_by_key(|(index, _)| *index);
            rows.extend(sorted_rows.into_iter().map(|(_, row)| row));
        } else {
            let mut row = self.seek_row(start, cancelled)?;
            while row < start.saturating_add(count) && self.total.is_none_or(|total| row < total) {
                interrupted(cancelled)?;
                let Some(record) = self.reader.record()? else {
                    self.total = Some(row);
                    break;
                };
                self.columns = self.columns.max(record.len());
                rows.push(preview(record));
                row += 1;
                self.remember(row)?;
            }
            self.note_progress(row)?;
        }
        Ok(rows)
    }

    fn cell(&mut self, row: u64, column: usize, cancelled: &AtomicBool) -> io::Result<String> {
        if self.sorted.is_some() {
            let offset = self.offsets(row, 1)?.into_iter().next().ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "CSV row no longer exists"))?;
            self.reader.seek(offset)?;
        } else if self.seek_row(row, cancelled)? != row {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "CSV row no longer exists"));
        }
        interrupted(cancelled)?;
        let record = self.reader.record()?.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "CSV row no longer exists"))?;
        Ok(record.into_iter().nth(column).unwrap_or_default())
    }
}

fn run(
    view: Arc<FileView>,
    encoding: Encoding,
    bom: usize,
    selected: Option<Separator>,
    separator_out: Arc<Mutex<Option<Separator>>>,
    ctx: egui::Context,
    id: u64,
    sort: Vec<SortKey>,
    work: Receiver<Work>,
    open: Sender<Response>,
    cancelled: Arc<AtomicBool>,
) -> io::Result<()> {
    interrupted(&cancelled)?;
    let cached = {
        let mut state = view.state();
        match &mut *state {
            FileState::Open { doc, .. } if doc.len() <= MEMORY_SORT_FILE_LIMIT => doc.bytes(0, doc.len()).ok(),
            _ => None,
        }
    };
    let mut source: Box<dyn ByteSource> = match cached {
        Some(bytes) => Box::new(MemSource(bytes)),
        None => view.open_source()?,
    };
    interrupted(&cancelled)?;
    let size = source.len();
    let mut prefix = vec![0; size.min(64 * 1024) as usize];
    let n = source.read_at(0, &mut prefix)?;
    interrupted(&cancelled)?;
    prefix.truncate(n);
    let separator = selected.unwrap_or_else(|| csv::detect(&prefix, encoding, bom));
    *separator_out.lock().map_err(|_| io::Error::other("CSV separator lock poisoned"))? = Some(separator);
    let mut reader = Reader::new(SeekableSource::new(Source(source)), encoding, separator);
    reader.seek(bom as u64)?;
    let header = reader.record()?.unwrap_or_default();
    interrupted(&cancelled)?;
    let first = reader.position()?;
    let columns = header.len();
    let mut csv = CsvReader { reader, size, checkpoints: BTreeMap::from([(0, first)]), header, columns, read: 0, estimated: 1, total: None, sorted: None };
    send(&open, &ctx, schema(id, &csv.header, csv.columns, Some(1)));
    send(&open, &ctx, status(id, 0, false, !sort.is_empty()));
    if !sort.is_empty() {
        csv.build_sort(&sort, cancelled.clone(), &open, &ctx, id)?;
        send(&open, &ctx, schema(id, &csv.header, csv.columns, csv.total));
        send(&open, &ctx, status(id, csv.read, true, false));
    }
    while let Ok(job) = work.recv() {
        interrupted(&cancelled)?;
        if job.cancelled.load(Ordering::Acquire) {
            continue;
        }
        let job_id = job.request.id();
        let result = match job.request {
            Request::RowsFetch { id: request_id, offset, limit, to_end, .. } => if to_end && csv.total.is_none() {
                csv.seek_row(u64::MAX, &job.cancelled).map(|_| Vec::new())
            } else if to_end {
                Ok(Vec::new())
            } else {
                csv.page(offset, limit, &job.cancelled)
            }
            .and_then(|rows| {
                let estimate = csv.total.unwrap_or(csv.estimated);
                send(&open, &ctx, schema(id, &csv.header, csv.columns, Some(estimate)));
                send(&open, &ctx, status(id, csv.read, csv.total.is_some(), false));
                if !to_end {
                    send(&job.replies, &ctx, Response::Rows { id: request_id, offset, rows });
                }
                send(&job.replies, &ctx, done(request_id));
                Ok(())
            }),
            Request::Cell { id: request_id, row, column, .. } => {
                let column = column.parse::<usize>().map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid CSV column"));
                column.and_then(|column| csv.cell(row, column, &job.cancelled)).map(|text| {
                    send(&job.replies, &ctx, Response::CellValue { id: request_id, text, binary: false, cut: false });
                    send(&job.replies, &ctx, done(request_id));
                })
            }
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "Unsupported CSV request")),
        };
        if let Err(error) = result {
            if !job.cancelled.load(Ordering::Acquire) {
                send(&job.replies, &ctx, Response::Error { id: job_id, message: error.to_string(), code: None });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Bytes(Vec<u8>);

    impl ByteSource for Bytes {
        fn len(&self) -> u64 {
            self.0.len() as u64
        }

        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            let start = usize::try_from(offset).unwrap_or(usize::MAX).min(self.0.len());
            let count = buf.len().min(self.0.len() - start);
            buf[..count].copy_from_slice(&self.0[start..start + count]);
            Ok(count)
        }
    }

    struct CountedBytes {
        bytes: Bytes,
        reads: Arc<AtomicUsize>,
    }

    impl ByteSource for CountedBytes {
        fn len(&self) -> u64 {
            self.bytes.len()
        }

        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.bytes.read_at(offset, buf)
        }
    }

    fn reader(data: &str) -> CsvReader {
        let bytes = data.as_bytes().to_vec();
        let size = bytes.len() as u64;
        reader_from_source(Source(Box::new(Bytes(bytes))), size)
    }

    fn reader_from_source(source: Source, size: u64) -> CsvReader {
        let mut reader = Reader::new(SeekableSource::new(source), Encoding::Utf8, Separator::Comma);
        let header = reader.record().unwrap().unwrap();
        let first = reader.position().unwrap();
        CsvReader { reader, size, checkpoints: BTreeMap::from([(0, first)]), columns: header.len(), header, read: 0, estimated: 1, total: None, sorted: None }
    }

    fn disk_reader(data: &str) -> CsvReader {
        let mut csv = reader(data);
        csv.size = MEMORY_SORT_FILE_LIMIT + 1;
        csv
    }

    #[test]
    fn disk_sort_is_stable_handles_ragged_rows_and_cleans_up() {
        let mut csv = disk_reader("a,a\nb,2\na,2\na,10\na\n");
        let (tx, _) = mpsc::channel();
        let ctx = egui::Context::default();
        let cancel = Arc::new(AtomicBool::new(false));
        csv.build_sort(&[SortKey { column: "1".into(), desc: true }, SortKey { column: "0".into(), desc: false }], cancel.clone(), &tx, &ctx, 1).unwrap();
        let Some(Sorted::Disk { _file, .. }) = &csv.sorted else { panic!("expected a disk sort") };
        let path = _file.path().to_owned();
        assert!(path.is_file(), "sort index must be disk-backed");
        assert_eq!(csv.total, Some(4));
        let rows = csv.page(0, 4, &cancel).unwrap();
        assert_eq!(
            rows,
            vec![
                vec![RowValue::Text("a".into()), RowValue::Text("2".into())],
                vec![RowValue::Text("b".into()), RowValue::Text("2".into())],
                vec![RowValue::Text("a".into()), RowValue::Text("10".into())],
                vec![RowValue::Text("a".into())],
            ]
        );
        drop(csv);
        assert!(!path.exists(), "sort index should be removed");
    }

    #[test]
    fn preview_is_bounded_and_full_value_remains_available() {
        let long = "é".repeat(20_000);
        let mut csv = reader(&format!("value\n{long}\n"));
        let cancel = AtomicBool::new(false);
        let rows = csv.page(0, 1, &cancel).unwrap();
        let RowValue::Cut { text, len } = &rows[0][0] else { panic!("long value should be cut") };
        assert!(text.len() <= ROW_PREVIEW_BYTES);
        assert_eq!(*len, long.len() as u64);
        assert_eq!(csv.cell(0, 0, &cancel).unwrap(), long);
    }

    #[test]
    fn scans_stop_when_cancelled() {
        let mut csv = reader("a\n1\n2\n");
        let (_, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        drop(Replies { receiver, cancelled: cancel.clone(), id: 1, finished: false });
        assert_eq!(csv.seek_row(u64::MAX, &cancel).unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn disk_sort_paginates_beyond_the_first_pages() {
        let mut data = String::from("key,row\n");
        for i in (0..4096).rev() {
            data.push_str(&format!("{i:04},{i}\n"));
        }
        let mut csv = disk_reader(&data);
        let (tx, _) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        csv.build_sort(&[SortKey { column: "0".into(), desc: false }], cancel.clone(), &tx, &egui::Context::default(), 1).unwrap();
        let page = csv.page(2048, 16, &cancel).unwrap();
        assert_eq!(page.len(), 16);
        assert_eq!(page[0][0], RowValue::Text("2048".into()));
        assert_eq!(page[15][0], RowValue::Text("2063".into()));
    }

    #[test]
    fn disk_sort_keeps_equal_keys_in_input_order() {
        let mut csv = disk_reader("key,id\nx,first\nx,second\na,other\nx,third\n");
        let (tx, _) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        csv.build_sort(&[SortKey { column: "0".into(), desc: false }], cancel.clone(), &tx, &egui::Context::default(), 1).unwrap();
        assert_eq!(csv.cell(0, 1, &cancel).unwrap(), "other");
        let page = csv.page(1, 2, &cancel).unwrap();
        assert_eq!(page[0][1], RowValue::Text("first".into()));
        assert_eq!(page[1][1], RowValue::Text("second".into()));
        assert_eq!(csv.cell(3, 1, &cancel).unwrap(), "third");
        assert!(csv.page(4, 1, &cancel).unwrap().is_empty());
        assert!(csv.offsets(u64::MAX, 1).is_err());
    }

    #[test]
    fn disk_sort_handles_empty_csv() {
        let mut csv = disk_reader("key,id\n");
        let (tx, _) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        csv.build_sort(&[SortKey { column: "0".into(), desc: false }], cancel.clone(), &tx, &egui::Context::default(), 1).unwrap();
        assert!(csv.page(0, 1, &cancel).unwrap().is_empty());
    }

    #[test]
    fn small_csv_sorts_in_memory_with_disk_equivalent_results() {
        let data = "key,value,id\nb,2,first\na,2,second\na,10,third\na,,fourth\na,2,fifth\na\né,2,last\n";
        let keys = [SortKey { column: "1".into(), desc: true }, SortKey { column: "0".into(), desc: false }];
        let (tx, _) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let ctx = egui::Context::default();
        let mut memory = reader(data);
        let mut disk = disk_reader(data);
        memory.build_sort(&keys, cancel.clone(), &tx, &ctx, 1).unwrap();
        disk.build_sort(&keys, cancel.clone(), &tx, &ctx, 2).unwrap();
        assert!(matches!(memory.sorted, Some(Sorted::Memory(_))));
        assert_eq!(memory.page(0, 7, &cancel).unwrap(), disk.page(0, 7, &cancel).unwrap());
        assert_eq!(memory.page(2, 3, &cancel).unwrap(), disk.page(2, 3, &cancel).unwrap());
        assert_eq!(memory.cell(6, 2, &cancel).unwrap(), disk.cell(6, 2, &cancel).unwrap());
        assert!(memory.page(7, 1, &cancel).unwrap().is_empty());
        assert!(memory.offsets(u64::MAX, 1).is_err());
    }

    #[test]
    fn sorted_pages_read_nearby_rows_in_a_block() {
        let mut data = String::from("key,value\n");
        for i in (0..128).rev() {
            data.push_str(&format!("{i:03},{}\n", "x".repeat(90)));
        }
        assert!((12_000..14_000).contains(&data.len()));
        for disk in [false, true] {
            let reads = Arc::new(AtomicUsize::new(0));
            let source = Source(Box::new(CountedBytes { bytes: Bytes(data.as_bytes().to_vec()), reads: reads.clone() }));
            let mut csv = reader_from_source(source, data.len() as u64);
            if disk {
                csv.size = MEMORY_SORT_FILE_LIMIT + 1;
            }
            let (tx, _) = mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            csv.build_sort(&[SortKey { column: "0".into(), desc: false }], cancel.clone(), &tx, &egui::Context::default(), 1).unwrap();
            for start in [0, 16] {
                reads.store(0, Ordering::Relaxed);
                let page = csv.page(start, CSV_PAGE_SIZE, &cancel).unwrap();
                assert_eq!(page.len(), CSV_PAGE_SIZE as usize);
                for (i, row) in page.iter().enumerate() {
                    assert_eq!(row[0], RowValue::Text(format!("{:03}", start + i as u64)));
                }
                assert!(reads.load(Ordering::Relaxed) <= 1, "a page should need at most one block read");
            }
        }
    }

    #[test]
    fn sort_falls_back_to_disk_when_memory_index_is_too_large() {
        let rows = MEMORY_SORT_INDEX_LIMIT / std::mem::size_of::<(Vec<u8>, u64)>() + 1;
        let data = format!("key\n{}", "\n".repeat(rows));
        let mut csv = reader(&data);
        assert!(csv.size <= MEMORY_SORT_FILE_LIMIT);
        let (tx, _) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        csv.build_sort(&[SortKey { column: "0".into(), desc: false }], cancel.clone(), &tx, &egui::Context::default(), 1).unwrap();
        assert!(matches!(csv.sorted, Some(Sorted::Disk { .. })));
        assert_eq!(csv.total, Some(rows as u64));
        assert_eq!(csv.page(rows as u64 - 1, 1, &cancel).unwrap(), vec![vec![RowValue::Text(String::new())]]);
    }

    #[test]
    fn large_csv_sorts_on_disk() {
        let data = format!("key\n{}\n", "x".repeat(MEMORY_SORT_FILE_LIMIT as usize));
        let mut csv = reader(&data);
        let (tx, _) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        csv.build_sort(&[SortKey { column: "0".into(), desc: false }], cancel.clone(), &tx, &egui::Context::default(), 1).unwrap();
        assert!(matches!(csv.sorted, Some(Sorted::Disk { .. })));
        assert_eq!(csv.total, Some(1));
    }

    #[test]
    fn grid_page_size_limits_memory_for_wide_rows() {
        let columns = 16_384;
        let record = vec!["x".to_owned(); columns];
        let row = preview(record);
        assert_eq!(row.len(), columns);
        let preview_bytes: usize = row
            .iter()
            .map(|value| match value {
                RowValue::Text(text) | RowValue::Cut { text, .. } => text.len(),
                _ => 0,
            })
            .sum();
        assert!(preview_bytes <= ROW_PREVIEW_BYTES);
        let value_storage = CSV_PAGE_SIZE as usize * columns * std::mem::size_of::<RowValue>();
        assert!(value_storage <= 16 * 1024 * 1024, "page metadata uses {value_storage} bytes");
    }

    #[test]
    fn sort_keys_preserve_prefix_and_unicode_order() {
        let values = ["", "a", "a\0", "aa", "b", "é"];
        let mut ascending = values.to_vec();
        ascending.reverse();
        ascending.sort_by_key(|value| sort_key(&[(*value).to_owned()], &[(0, false)]));
        assert_eq!(ascending, values);
        ascending.sort_by_key(|value| sort_key(&[(*value).to_owned()], &[(0, true)]));
        assert_eq!(ascending, values.into_iter().rev().collect::<Vec<_>>());
    }
}
