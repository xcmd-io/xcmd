//! A viewed file's bytes, as far as they have been read, and its line map.
//!
//! The file is read in blocks of [`BLOCK`] bytes. The most recently used
//! blocks are kept (up to [`CACHE_BYTES`]); for every block ever read, the
//! number of lines starting in it is kept for good. That is all it takes to
//! map between byte offsets and line positions:
//!
//! * for blocks that were read, the counts are exact;
//! * for the rest, lines are as long on average as in the blocks read so
//!   far (80 bytes before anything is read).
//!
//! So the estimated number of lines, and with it the scrollbar, gets better
//! with every block read, and is exact once the whole file has been read.
//!
//! # Rows
//!
//! What the viewer scrolls through are *rows*: the lines of the file, except
//! that a line running through a whole block without a newline is broken at
//! the block's end. A row is therefore never longer than two blocks, and the
//! start of the row an offset is in can always be found by looking at two
//! blocks at most (a minified 200 MB one-line file scrolls like any other).
//! The row starts are offset 0, the offset after each newline (except at the
//! very end), and the start of each block that follows a block without
//! newlines.

use std::collections::HashMap;
use std::sync::Arc;

use super::encoding::Encoding;
use super::fenwick::Fenwick;
use super::format::{FormatKind, Formatter};
use super::text::{RowLayout, TextError};

/// Size of the blocks a file is read in.
pub const BLOCK: usize = 64 * 1024;
/// How much of a file's contents is kept in memory.
pub const CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Average row length assumed before anything has been read.
const DEFAULT_ROW_BYTES: f64 = 80.0;
const UNKNOWN: u32 = u32::MAX;

/// How the lines read so far end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnds {
    Lf,
    Crlf,
    /// Some with `CRLF`, some with `LF`.
    Mixed,
}

impl LineEnds {
    /// From how many lines end with `CRLF` and with `LF`; `None` if neither.
    pub fn of(crlf: u64, lf: u64) -> Option<Self> {
        match (crlf > 0, lf > 0) {
            (true, true) => Some(LineEnds::Mixed),
            (true, false) => Some(LineEnds::Crlf),
            (false, true) => Some(LineEnds::Lf),
            (false, false) => None,
        }
    }

    /// As status bars show it.
    pub fn label(self) -> &'static str {
        match self {
            LineEnds::Lf => "LF",
            LineEnds::Crlf => "CRLF",
            LineEnds::Mixed => "Mixed",
        }
    }
}

/// The block that has to be read before the answer is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Missing(pub u64);

pub struct Doc {
    len: u64,
    enc: Encoding,
    /// Cached blocks with when they were last used.
    cache: HashMap<u64, (Arc<[u8]>, u64)>,
    tick: u64,
    /// Newlines in each block read (UNKNOWN for the others).
    newlines: Vec<u32>,
    /// Per block: bytes, if read (so the known bytes before a block can be summed).
    known_bytes: Fenwick,
    /// Per block: rows starting in it (see `row_weight`), if read.
    rows: Fenwick,
    /// Per block: newlines, if read.
    lines: Fenwick,
    /// Per block read: lines ending with `CRLF` and with `LF` alone; and
    /// their sums.
    ends: Vec<(u32, u32)>,
    total_ends: (u64, u64),
    total_known_bytes: u64,
    total_known_rows: u64,
    /// The last block was read and ends with a newline.
    ends_with_newline: bool,
    formatter: Option<Formatter>,
}

impl Doc {
    pub fn new(len: u64, enc: Encoding) -> Self {
        let n = len.div_ceil(BLOCK as u64) as usize;
        Doc {
            len,
            enc,
            cache: HashMap::new(),
            tick: 0,
            newlines: vec![UNKNOWN; n],
            known_bytes: Fenwick::new(n),
            rows: Fenwick::new(n),
            lines: Fenwick::new(n),
            ends: vec![(0, 0); n],
            total_ends: (0, 0),
            total_known_bytes: 0,
            total_known_rows: 0,
            ends_with_newline: false,
            formatter: None,
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn begin_format_frame(&mut self, kind: Option<FormatKind>) {
        if self.formatter.as_ref().map(|f| f.kind) != kind {
            self.formatter = kind.map(Formatter::new);
        }
        if let Some(f) = &mut self.formatter { f.begin_frame(); }
    }

    pub fn is_formatted(&self) -> bool { self.formatter.is_some() }

    pub(super) fn format_layout(&mut self, row: u64, raw: RowLayout) -> Result<Arc<RowLayout>, TextError> {
        let Some(mut formatter) = self.formatter.take() else { return Ok(Arc::new(raw)); };
        let result = formatter.layout(self, row, raw);
        self.formatter = Some(formatter);
        result
    }

    fn reset_format(&mut self) {
        self.formatter = self.formatter.as_ref().map(|f| Formatter::new(f.kind));
    }

    /// Reads the file in another encoding. Between encodings whose lines end
    /// the same way (all but UTF-16) nothing changes but how characters are
    /// shown; otherwise the lines are counted again, from the blocks still
    /// kept.
    pub fn set_encoding(&mut self, enc: Encoding) {
        if enc == self.enc {
            return;
        }
        self.reset_format();
        if enc.ascii_newlines() && self.enc.ascii_newlines() {
            self.enc = enc;
            return;
        }
        let mut d = Doc::new(self.len, enc);
        d.formatter = self.formatter.take();
        for (&b, (data, _)) in &self.cache {
            d.insert(b, data.clone());
        }
        *self = d;
    }

    /// The file grew to `len` (what was there is unchanged). What was read
    /// of it is kept, but for its last block if that was not whole: it is
    /// read again.
    pub fn grow(&mut self, len: u64) {
        if len <= self.len {
            return;
        }
        let mut grown = Doc::new(len, self.enc);
        let whole = Self::block_of(self.len) as usize; // blocks entirely within the old length
        grown.formatter = self.formatter.take().map(|mut f| {
            f.grow(whole as u64 * BLOCK as u64);
            f
        });
        for b in 0..whole.min(self.newlines.len()) {
            let nl = self.newlines[b];
            if nl == UNKNOWN {
                continue;
            }
            // Its row starts can change now that it isn't the last block.
            let weight = grown.row_weight(b as u64, nl);
            grown.newlines[b] = nl;
            grown.known_bytes.add(b, BLOCK as u64);
            grown.rows.add(b, weight);
            grown.lines.add(b, u64::from(nl));
            let ends = self.ends[b];
            grown.ends[b] = ends;
            grown.total_ends.0 += u64::from(ends.0);
            grown.total_ends.1 += u64::from(ends.1);
            grown.total_known_bytes += BLOCK as u64;
            grown.total_known_rows += weight;
        }
        for (&b, (data, tick)) in &self.cache {
            if (b as usize) < whole {
                grown.cache.insert(b, (data.clone(), *tick));
            }
        }
        grown.tick = self.tick;
        *self = grown;
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn encoding(&self) -> Encoding {
        self.enc
    }

    pub fn n_blocks(&self) -> u64 {
        self.newlines.len() as u64
    }

    fn block_start(b: u64) -> u64 {
        b * BLOCK as u64
    }

    fn block_len(&self, b: u64) -> usize {
        (self.len - Self::block_start(b)).min(BLOCK as u64) as usize
    }

    /// The block `offset` is in.
    pub fn block_of(offset: u64) -> u64 {
        offset / BLOCK as u64
    }

    pub fn is_cached(&self, b: u64) -> bool {
        self.cache.contains_key(&b)
    }

    /// The block has been read (it may no longer be cached).
    pub fn is_known(&self, b: u64) -> bool {
        self.newlines.get(b as usize).is_some_and(|&n| n != UNKNOWN)
    }

    /// The whole file has been read at some point.
    pub fn fully_known(&self) -> bool {
        self.total_known_bytes == self.len
    }

    /// How much of the file has been read, 0–1.
    pub fn known_fraction(&self) -> f64 {
        if self.len == 0 { 1.0 } else { self.total_known_bytes as f64 / self.len as f64 }
    }

    /// Adds a block that was read (`data` is all of it: `BLOCK` bytes, or
    /// what is left at the end of the file).
    pub fn insert(&mut self, b: u64, data: Arc<[u8]>) {
        if b >= self.n_blocks() || data.len() != self.block_len(b) {
            return; // the file changed size: not this document's block
        }
        if self.cache.get(&b).is_some_and(|(old, _)| old.as_ref() != data.as_ref()) {
            self.reset_format();
        }
        self.count(b, &data);
        self.tick += 1;
        self.cache.insert(b, (data, self.tick));
        if self.cache.len() * BLOCK > CACHE_BYTES {
            if let Some(&oldest) = self.cache.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| k) {
                self.cache.remove(&oldest);
            }
        }
    }

    /// Counts the lines of a block that was read (for something else: a
    /// search), without keeping it.
    pub fn count(&mut self, b: u64, data: &[u8]) {
        if b >= self.n_blocks() || data.len() != self.block_len(b) || self.is_known(b) {
            return;
        }
        let nl = self.enc.count_newlines(data);
        if b + 1 == self.n_blocks() {
            self.ends_with_newline = self.enc.prev_newline_end(data, data.len()) == Some(data.len());
        }
        let weight = self.row_weight(b, nl);
        self.newlines[b as usize] = nl;
        self.known_bytes.add(b as usize, data.len() as u64);
        self.rows.add(b as usize, weight);
        self.lines.add(b as usize, u64::from(nl));
        let ends = self.enc.count_line_ends(data);
        self.ends[b as usize] = ends;
        self.total_ends.0 += u64::from(ends.0);
        self.total_ends.1 += u64::from(ends.1);
        self.total_known_bytes += data.len() as u64;
        self.total_known_rows += weight;
    }

    /// Counts the lines of the whole blocks in `data`, read at `at`.
    pub fn count_range(&mut self, at: u64, data: &[u8]) {
        let end = at + data.len() as u64;
        let mut b = at.div_ceil(BLOCK as u64);
        while b < self.n_blocks() {
            let start = Self::block_start(b);
            let stop = start + self.block_len(b) as u64;
            if stop > end {
                break;
            }
            self.count(b, &data[(start - at) as usize..(stop - at) as usize]);
            b += 1;
        }
    }

    /// The row starts a block accounts for: those after its newlines (not
    /// at the end of the file), and the start of the next block if it has
    /// no newline at all.
    fn row_weight(&self, b: u64, nl: u32) -> u64 {
        let last = b + 1 == self.n_blocks();
        let mut w = u64::from(nl);
        if last && nl > 0 && self.ends_with_newline {
            w -= 1;
        }
        if nl == 0 && !last {
            w += 1;
        }
        w
    }

    /// A cached block (and marks it used).
    pub fn block(&mut self, b: u64) -> Result<Arc<[u8]>, Missing> {
        self.tick += 1;
        let tick = self.tick;
        match self.cache.get_mut(&b) {
            Some((data, t)) => {
                *t = tick;
                Ok(data.clone())
            }
            None => Err(Missing(b)),
        }
    }

    /// The bytes `from..to` (both within the file), if cached.
    pub fn bytes(&mut self, from: u64, to: u64) -> Result<Vec<u8>, Missing> {
        let mut out = Vec::with_capacity((to - from) as usize);
        let mut at = from;
        while at < to {
            let b = Self::block_of(at);
            let data = self.block(b)?;
            let local = (at - Self::block_start(b)) as usize;
            let end = ((to - Self::block_start(b)) as usize).min(data.len());
            out.extend_from_slice(&data[local..end]);
            at = Self::block_start(b) + end as u64;
        }
        Ok(out)
    }

    /// The blocks in `from..to` that are not cached.
    pub fn missing(&self, from: u64, to: u64) -> Vec<u64> {
        if self.len == 0 || from >= to {
            return Vec::new();
        }
        let last = Self::block_of(to.min(self.len) - 1);
        (Self::block_of(from)..=last).filter(|b| !self.is_cached(*b)).collect()
    }

    /// Average bytes per row, in what has been read so far.
    pub fn bytes_per_row(&self) -> f64 {
        if self.total_known_rows > 0 {
            self.total_known_bytes as f64 / self.total_known_rows as f64
        } else {
            (self.total_known_bytes as f64).max(DEFAULT_ROW_BYTES)
        }
    }

    /// Estimated rows starting before block `b`'s start (exact up to `b` when
    /// everything before it was read). `b` may be `n_blocks()`.
    fn rows_before_block(&self, b: u64) -> f64 {
        let bytes = Self::block_start(b).min(self.len);
        let known = self.known_bytes.prefix(b as usize);
        self.rows.prefix(b as usize) as f64 + (bytes - known) as f64 / self.bytes_per_row()
    }

    /// Estimated number of rows (exact once the file has been read).
    pub fn total_rows(&self) -> f64 {
        1.0 + self.rows_before_block(self.n_blocks())
    }

    /// Where `x` is, in rows from the top: the row starting at `x` is row
    /// `row_pos(x)` (exactly, where everything before it was read); between
    /// row starts it grows steadily.
    pub fn row_pos(&mut self, x: u64) -> f64 {
        if self.len == 0 {
            return 0.0;
        }
        let x = x.min(self.len);
        let b = Self::block_of(x).min(self.n_blocks() - 1);
        let base = self.rows_before_block(b);
        let local = (x - Self::block_start(b)) as usize;
        let within = match self.block(b) {
            Ok(data) => f64::from(self.enc.count_newlines(&data[..local])),
            Err(_) if self.is_known(b) => {
                let span = self.rows_before_block(b + 1) - base;
                span * local as f64 / self.block_len(b) as f64
            }
            Err(_) => local as f64 / self.bytes_per_row(),
        };
        base + within
    }

    /// The offset at row position `pos` (as from `row_pos`), approximately:
    /// what is not cached is interpolated. Snap the result with `row_start`.
    pub fn offset_at(&mut self, pos: f64) -> u64 {
        if self.len == 0 || pos <= 0.0 {
            return 0;
        }
        // The last block starting at or before `pos`.
        let (mut lo, mut hi) = (0u64, self.n_blocks() - 1);
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if self.rows_before_block(mid) <= pos {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let b = lo;
        let base = self.rows_before_block(b);
        let start = Self::block_start(b);
        let within = pos - base;
        if let Ok(data) = self.block(b) {
            // The row start after `within` newlines.
            let mut k = within.floor() as u64;
            let mut at = 0;
            while k > 0 {
                match self.enc.next_newline_end(&data, at) {
                    Some(end) => at = end,
                    None => break,
                }
                k -= 1;
            }
            return (start + at as u64).min(self.len - 1);
        }
        let span = self.rows_before_block(b + 1) - base;
        let frac = if span > 0.0 { (within / span).clamp(0.0, 1.0) } else { 0.0 };
        (start + (frac * self.block_len(b) as f64) as u64).min(self.len - 1)
    }

    /// The exact line number (from 1) of offset `x`, if everything before it
    /// has been read.
    pub fn line_number(&mut self, x: u64) -> Option<u64> {
        if self.len == 0 {
            return Some(1);
        }
        let x = x.min(self.len);
        let b = Self::block_of(x).min(self.n_blocks() - 1);
        if self.known_bytes.prefix(b as usize) != Self::block_start(b) {
            return None;
        }
        let data = self.block(b).ok()?;
        let local = (x - Self::block_start(b)) as usize;
        Some(1 + self.lines.prefix(b as usize) + u64::from(self.enc.count_newlines(&data[..local])))
    }

    /// Where counting lines to line `line` (from 1) can start, from what has
    /// been read: an offset at or before that line's start, and the line
    /// it is in. (The start of the last block before it, with every block
    /// before that one read.)
    pub fn count_start(&self, line: u64) -> (u64, u64) {
        let n = self.n_blocks();
        // Blocks 0..k have all been read.
        let (mut lo, mut hi) = (0u64, n);
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if self.known_bytes.prefix(mid as usize) == Self::block_start(mid).min(self.len) {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let k = lo;
        // The last block start up to `k` with fewer than `line - 1` newlines before it.
        let before = line.saturating_sub(1);
        let (mut lo, mut hi) = (0u64, k.min(n.saturating_sub(1)));
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if self.lines.prefix(mid as usize) < before {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        (Self::block_start(lo), self.lines.prefix(lo as usize) + 1)
    }

    /// How the lines end, in what has been read of the file (`None`: no
    /// line end there).
    pub fn line_ends(&self) -> Option<LineEnds> {
        LineEnds::of(self.total_ends.0, self.total_ends.1)
    }

    /// Lines in the file, if all of it has been read (a newline at the very
    /// end doesn't start another line).
    pub fn line_count(&self) -> Option<u64> {
        if !self.fully_known() {
            return None;
        }
        let total = self.lines.prefix(self.newlines.len());
        Some(total + 1 - u64::from(self.ends_with_newline))
    }

    /// The start of the row `x` is in.
    pub fn row_start(&mut self, x: u64) -> Result<u64, Missing> {
        if self.len == 0 {
            return Ok(0);
        }
        let x = x.min(self.len - 1);
        let b = Self::block_of(x);
        let start = Self::block_start(b);
        let data = self.block(b)?;
        // A newline wholly before `x`, or ending at `x` itself.
        let local = (x - start) as usize;
        if let Some(end) = self.enc.prev_newline_end(&data, local) {
            return Ok(start + end as u64);
        }
        if b == 0 {
            return Ok(0);
        }
        let prev = self.block(b - 1)?;
        Ok(match self.enc.prev_newline_end(&prev, prev.len()) {
            Some(end) => Self::block_start(b - 1) + end as u64,
            // No newline in the block before: the row starts with this block.
            None => start,
        })
    }

    /// The start of the row after the one starting at `x`; `None` if it is
    /// the last row.
    pub fn next_row(&mut self, x: u64) -> Result<Option<u64>, Missing> {
        if x >= self.len {
            return Ok(None);
        }
        let len = self.len;
        let in_file = |s: u64| (s < len).then_some(s);
        let b = Self::block_of(x);
        let start = Self::block_start(b);
        let data = self.block(b)?;
        if let Some(end) = self.enc.next_newline_end(&data, (x - start) as usize) {
            return Ok(in_file(start + end as u64));
        }
        let next = Self::block_start(b + 1);
        if next >= self.len {
            return Ok(None);
        }
        if self.enc.next_newline_end(&data, 0).is_none() {
            return Ok(Some(next)); // a block without newlines is a row by itself
        }
        let data = self.block(b + 1)?;
        Ok(match self.enc.next_newline_end(&data, 0) {
            Some(end) => in_file(next + end as u64),
            None => in_file(Self::block_start(b + 2)),
        })
    }

    /// The start of the row before the one starting at `x`; `None` for the first.
    pub fn prev_row(&mut self, x: u64) -> Result<Option<u64>, Missing> {
        if x == 0 {
            return Ok(None);
        }
        self.row_start(x - 1).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_ends_of_what_was_read() {
        let mut data = vec![b'x'; BLOCK + 10];
        data[5] = b'\n';
        data[3] = b'\r';
        data[4] = b'\r';
        let mut doc = Doc::new(data.len() as u64, Encoding::Utf8);
        assert_eq!(doc.line_ends(), None);
        doc.insert(0, data[..BLOCK].into());
        assert_eq!(doc.line_ends(), Some(LineEnds::Crlf));
        data[BLOCK + 3] = b'\n';
        doc.insert(1, data[BLOCK..].into());
        assert_eq!(doc.line_ends(), Some(LineEnds::Mixed));
        // Grown: the whole blocks read are kept, and so are their line ends.
        doc.grow(data.len() as u64 + 1);
        assert_eq!(doc.line_ends(), Some(LineEnds::Crlf));
    }

    /// The row starts, by the definition in the module documentation.
    fn naive_starts(data: &[u8], enc: Encoding) -> Vec<u64> {
        let mut s = vec![0u64];
        let mut at = 0;
        while let Some(end) = enc.next_newline_end(data, at) {
            if end < data.len() {
                s.push(end as u64);
            }
            at = end;
        }
        for (k, chunk) in data.chunks(BLOCK).enumerate() {
            let boundary = ((k + 1) * BLOCK) as u64;
            if enc.next_newline_end(chunk, 0).is_none() && (boundary as usize) < data.len() {
                s.push(boundary);
            }
        }
        s.sort_unstable();
        s.dedup();
        s
    }

    fn doc_with(data: &[u8], enc: Encoding, blocks: impl IntoIterator<Item = u64>) -> Doc {
        let mut d = Doc::new(data.len() as u64, enc);
        for b in blocks {
            let s = b as usize * BLOCK;
            d.insert(b, data[s..(s + BLOCK).min(data.len())].into());
        }
        d
    }

    fn sample() -> Vec<u8> {
        let mut t = Vec::new();
        for i in 0..3000 {
            t.extend_from_slice(format!("line {i} {}\r\n", "x".repeat(i % 37)).as_bytes());
        }
        t.extend(std::iter::repeat_n(b'z', 150_000)); // a line across three blocks
        t.push(b'\n');
        t.extend(std::iter::repeat_n(b'q', BLOCK - 1)); // a line that ends a block exactly
        t.push(b'\n');
        for i in 0..2000 {
            t.extend_from_slice(format!("{i}\n").as_bytes());
        }
        t.extend_from_slice(b"\n\nlast");
        t
    }

    #[test]
    fn rows_match_the_definition() {
        for enc in [Encoding::Utf8, Encoding::Utf16Le] {
            let text = sample();
            let data: Vec<u8> = if enc == Encoding::Utf8 {
                text
            } else {
                String::from_utf8(text).unwrap().encode_utf16().flat_map(u16::to_le_bytes).collect()
            };
            let starts = naive_starts(&data, enc);
            let mut d = doc_with(&data, enc, 0..(data.len().div_ceil(BLOCK) as u64));
            assert!(d.fully_known());
            assert_eq!(d.total_rows(), starts.len() as f64, "{enc:?}");
            for (i, &s) in starts.iter().enumerate() {
                assert_eq!(d.row_pos(s), i as f64, "row_pos at {s}");
                let at = d.offset_at(i as f64);
                assert_eq!(d.row_start(at).unwrap(), s, "offset_at row {i}, snapped");
                let next = starts.get(i + 1).copied();
                assert_eq!(d.next_row(s).unwrap(), next, "next_row of {s}");
                assert_eq!(d.prev_row(s).unwrap(), i.checked_sub(1).map(|p| starts[p]), "prev_row of {s}");
                // Every offset inside the row maps back to its start.
                let end = next.unwrap_or(data.len() as u64);
                for x in [s, (s + end) / 2, end - 1] {
                    if enc.unit() == 1 || x % 2 == 0 {
                        assert_eq!(d.row_start(x).unwrap(), s, "row_start({x})");
                    }
                }
                assert!(end - s <= 2 * BLOCK as u64, "rows are at most two blocks long");
            }
        }
    }

    #[test]
    fn line_numbers_are_exact_only_with_everything_before_read() {
        let data = sample();
        let n = data.len().div_ceil(BLOCK) as u64;
        let mut d = doc_with(&data, Encoding::Utf8, [0, 2]);
        assert_eq!(d.line_number(0), Some(1));
        let at = data.iter().position(|&b| b == b'\n').unwrap() as u64 + 1;
        assert_eq!(d.line_number(at), Some(2));
        assert_eq!(d.line_number(2 * BLOCK as u64 + 5), None, "block 1 not read");
        let mut d = doc_with(&data, Encoding::Utf8, 0..n);
        let x = data.len() as u64 - 2;
        let expected = 1 + data[..x as usize].iter().filter(|&&b| b == b'\n').count() as u64;
        assert_eq!(d.line_number(x), Some(expected));
        assert_eq!(d.line_count(), Some(1 + data.iter().filter(|&&b| b == b'\n').count() as u64));
        let mut ends = b"a\nb\n".to_vec();
        let d2 = doc_with(&ends, Encoding::Utf8, [0]);
        assert_eq!(d2.line_count(), Some(2));
        ends.push(b'c');
        assert_eq!(doc_with(&ends, Encoding::Utf8, [0]).line_count(), Some(3));
        assert_eq!(doc_with(b"", Encoding::Utf8, []).line_count(), Some(1));
    }

    #[test]
    fn estimates_from_what_was_read() {
        // 10 MB of 100-byte lines.
        let line = format!("{}\n", "y".repeat(99));
        let data = line.repeat(100_000).into_bytes();
        let real = data.len() as f64 / 100.0;
        let mut d = Doc::new(data.len() as u64, Encoding::Utf8);
        // Nothing read: 80 bytes per row.
        assert!((d.total_rows() - (1.0 + data.len() as f64 / 80.0)).abs() < 1.0);
        let block = |b: usize| -> Arc<[u8]> { data[b * BLOCK..((b + 1) * BLOCK).min(data.len())].into() };
        d.insert(0, block(0));
        assert!((d.total_rows() - real).abs() / real < 0.001, "{} vs {real}", d.total_rows());
        // A jump to the middle lands within a block of the right place.
        let x = d.offset_at(real / 2.0);
        assert!((x as f64 - data.len() as f64 / 2.0).abs() < BLOCK as f64, "{x}");
        assert_eq!(d.row_start(x), Err(Missing(Doc::block_of(x))));
        let b = Doc::block_of(x);
        d.insert(b, block(b as usize));
        let s = d.row_start(x).unwrap();
        assert_eq!(s % 100, 0, "snapped to a line start");
        // Positions only grow with the offset, read or not.
        let mut last = -1.0;
        for x in (0..data.len() as u64).step_by(7919) {
            let p = d.row_pos(x);
            assert!(p >= last, "row_pos is monotonic at {x}");
            last = p;
        }
        assert!(last <= d.total_rows());
    }

    #[test]
    fn blocks_of_long_lines_estimate_sensibly() {
        // A 1 MB file of a single line: 16 rows (one per block).
        let data = vec![b'a'; 1 << 20];
        let d = doc_with(&data, Encoding::Utf8, [0]);
        assert!(d.total_rows() >= 2.0 && d.total_rows() <= 17.0, "{}", d.total_rows());
        let d = doc_with(&data, Encoding::Utf8, 0..16);
        assert_eq!(d.total_rows(), 16.0);
    }

    #[test]
    fn cache_is_bounded_but_counts_stay() {
        let data = vec![b'\n'; CACHE_BYTES * 2];
        let n = data.len().div_ceil(BLOCK) as u64;
        let mut d = doc_with(&data, Encoding::Utf8, 0..n);
        assert!(d.cache.len() * BLOCK <= CACHE_BYTES);
        assert!(!d.is_cached(0));
        assert!(d.fully_known());
        assert_eq!(d.total_rows(), data.len() as f64);
        assert_eq!(d.missing(0, 2 * BLOCK as u64), vec![0, 1]);
        assert_eq!(d.bytes(0, 10), Err(Missing(0)));
        let last = data.len() as u64;
        assert_eq!(d.bytes(last - 3, last).unwrap(), b"\n\n\n");
    }

    #[test]
    fn counts_what_a_search_read() {
        let data = sample();
        let n = data.len().div_ceil(BLOCK) as u64;
        let mut d = Doc::new(data.len() as u64, Encoding::Utf8);
        // Not aligned: only the whole blocks in it are counted.
        d.count_range(1000, &data[1000..3 * BLOCK + 10]);
        assert!(!d.is_known(0) && d.is_known(1) && d.is_known(2) && !d.is_known(3));
        assert!(!d.is_cached(1), "counted, not kept");
        d.count_range(0, &data);
        assert!(d.fully_known());
        let full = doc_with(&data, Encoding::Utf8, 0..n);
        assert_eq!(d.total_rows(), full.total_rows());
        assert_eq!(d.line_count(), full.line_count());
    }

    #[test]
    fn grows_keeping_what_was_read() {
        let data = sample();
        let n = data.len().div_ceil(BLOCK) as u64;
        // Read as a shorter file: 2.5 blocks, all of it.
        let short = &data[..2 * BLOCK + BLOCK / 2];
        let mut d = doc_with(short, Encoding::Utf8, 0..3);
        assert!(d.fully_known());
        d.grow(data.len() as u64);
        assert_eq!(d.len(), data.len() as u64);
        assert!(d.is_known(0) && d.is_known(1) && d.is_cached(1), "whole blocks are kept");
        assert!(!d.is_known(2) && !d.is_cached(2), "the old last block is read again");
        for b in 2..n {
            let s = b as usize * BLOCK;
            d.insert(b, data[s..(s + BLOCK).min(data.len())].into());
        }
        let full = doc_with(&data, Encoding::Utf8, 0..n);
        assert_eq!(d.total_rows(), full.total_rows());
        assert_eq!(d.line_count(), full.line_count());
        // A block that was the last (and whole) is counted as one that isn't.
        let mut d = doc_with(&data[..BLOCK], Encoding::Utf8, [0]);
        d.grow(data.len() as u64);
        for b in 1..n {
            let s = b as usize * BLOCK;
            d.insert(b, data[s..(s + BLOCK).min(data.len())].into());
        }
        assert_eq!(d.total_rows(), full.total_rows());
        d.grow(10);
        assert_eq!(d.len(), data.len() as u64, "it never shrinks");
    }

    #[test]
    fn where_to_count_lines_from() {
        let line = format!("{}\n", "z".repeat(99)); // 100 bytes a line: 655.36 lines a block
        let data = line.repeat(5000).into_bytes();
        let mut d = Doc::new(data.len() as u64, Encoding::Utf8);
        assert_eq!(d.count_start(4000), (0, 1), "nothing read: from the start");
        for b in 0..3u64 {
            let s = b as usize * BLOCK;
            d.insert(b, data[s..s + BLOCK].into());
        }
        d.insert(6, data[6 * BLOCK..7 * BLOCK].into()); // not after a gap
        let (at, l) = d.count_start(4000);
        assert_eq!(at, 3 * BLOCK as u64, "where what was read without a gap ends");
        assert_eq!(l, 1 + data[..at as usize].iter().filter(|&&b| b == b'\n').count() as u64);
        let (at, l) = d.count_start(700);
        assert_eq!((at, l), (BLOCK as u64, 656), "the block line 700 is in");
        assert_eq!(d.count_start(1), (0, 1));
    }

    #[test]
    fn another_encoding() {
        let data = sample();
        let n = data.len().div_ceil(BLOCK) as u64;
        let mut d = doc_with(&data, Encoding::Utf8, 0..n);
        let rows = d.total_rows();
        d.set_encoding(Encoding::Windows1250);
        assert_eq!((d.encoding(), d.total_rows(), d.fully_known()), (Encoding::Windows1250, rows, true), "the same lines");
        d.set_encoding(Encoding::Utf16Le);
        assert_eq!(d.encoding(), Encoding::Utf16Le);
        assert!(d.total_rows() != rows, "counted again");
        assert!(d.is_cached(n - 1), "from the blocks kept");
    }

    #[test]
    fn empty_and_tiny_files() {
        let mut d = Doc::new(0, Encoding::Utf8);
        assert_eq!(d.total_rows(), 1.0);
        assert_eq!(d.row_start(0), Ok(0));
        assert_eq!(d.next_row(0), Ok(None));
        assert_eq!(d.offset_at(5.0), 0);
        let mut d = doc_with(b"x", Encoding::Utf8, [0]);
        assert_eq!(d.total_rows(), 1.0);
        assert_eq!(d.next_row(0), Ok(None));
    }
}
