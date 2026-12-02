//! Scrolling through text: where the top of the view is, moving it by
//! lines, and the lines on screen. With wrapping on, a row (a line of the
//! file) takes as many screen lines as its text needs at the view's width.
//!
//! Text is shown in a monospaced font: a line wraps after `cols` characters,
//! and a tab moves to the next multiple of [`TAB`] columns.

use super::doc::{Doc, Missing};
use std::ops::Range;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextError {
    Read(Missing),
    /// Formatting resumes on the next frame, without blocking the UI.
    Pending,
}

impl From<Missing> for TextError {
    fn from(value: Missing) -> Self { Self::Read(value) }
}

/// Columns between tab stops.
pub const TAB: usize = 4;

/// One column on screen: the character shown there, and where in its row
/// (in bytes) the character it shows starts. A tab takes several cells
/// with the same offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub at: u32,
    pub synthetic: bool,
}

/// A row as shown: its cells, and where its line end starts.
///
/// The positions a cursor can be at in a row are the offsets of its cells
/// and the end of its text, `content`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowLayout {
    pub cells: Vec<Cell>,
    /// Bytes before the line end (`\n`, `\r\n`): all of them in a row
    /// that was broken at a block's end.
    pub content: u32,
    /// The row's length in bytes, its line end included.
    pub len: u32,
    /// Display-only line starts within this source row.
    pub breaks: Vec<usize>,
}

impl RowLayout {
    /// The first cell at or after `rel`, or `cells.len()` (the end).
    pub fn index_of(&self, rel: u32) -> usize {
        let mut i = self.cells.partition_point(|c| c.at < rel);
        while self.cells.get(i).is_some_and(|c| c.synthetic) { i += 1; }
        i
    }

    /// Where the cursor is when it is before cell `idx`.
    pub fn rel_at(&self, idx: usize) -> u32 {
        self.cells.get(idx).map_or(self.content, |c| c.at)
    }

    /// The cursor position before `rel` in this row.
    pub fn prev(&self, rel: u32) -> Option<u32> {
        let i = self.cells.partition_point(|c| c.at < rel);
        self.cells[..i].iter().rev().find(|c| !c.synthetic).map(|c| c.at)
    }

    /// The cursor position after `rel` in this row.
    pub fn next(&self, rel: u32) -> Option<u32> {
        let i = self.cells.partition_point(|c| c.at <= rel);
        match self.cells.get(i) {
            Some(c) => Some(c.at),
            None => (rel < self.content).then_some(self.content),
        }
    }

    /// The screen lines it takes (`cols`: the wrapping width).
    pub fn lines(&self, cols: Option<usize>) -> usize {
        if cols.is_none() { return self.breaks.len() + 1; }
        let mut start = 0;
        self.breaks.iter().copied().chain(std::iter::once(self.cells.len())).map(|end| {
            let n = screen_lines(end - start, cols);
            start = end;
            n
        }).sum()
    }

    /// The screen line the cursor before cell `idx` is on. At the end of a
    /// row that fills its last line, that is the last line, not one more.
    pub fn line_of(&self, idx: usize, cols: Option<usize>) -> usize {
        if cols.is_none() { return self.breaks.partition_point(|&start| start <= idx); }
        let mut start = 0;
        let mut line = 0;
        for end in self.breaks.iter().copied().chain(std::iter::once(self.cells.len())) {
            let n = screen_lines(end - start, cols);
            if idx < end || end == self.cells.len() {
                return line + match cols {
                    Some(c) if c > 0 => ((idx.saturating_sub(start)) / c).min(n - 1),
                    _ => 0,
                };
            }
            line += n;
            start = end;
        }
        line.saturating_sub(1)
    }

    pub fn line_range(&self, mut line: usize, cols: Option<usize>) -> Range<usize> {
        if cols.is_none() {
            if line > self.breaks.len() { return self.cells.len()..self.cells.len(); }
            let start = if line == 0 { 0 } else { self.breaks[line - 1] };
            return start..self.breaks.get(line).copied().unwrap_or(self.cells.len());
        }
        let mut start = 0;
        for end in self.breaks.iter().copied().chain(std::iter::once(self.cells.len())) {
            let n = screen_lines(end - start, cols);
            if line < n {
                return match cols {
                    Some(c) if c > 0 => (start + line * c).min(end)..(start + (line + 1) * c).min(end),
                    _ => start..end,
                };
            }
            line -= n;
            start = end;
        }
        self.cells.len()..self.cells.len()
    }
}

/// Lays out a row's bytes: tabs expanded to the next multiple of [`TAB`],
/// other control characters as `·`, a byte order mark not shown.
pub fn layout(doc: &Doc, bytes: &[u8]) -> RowLayout {
    let enc = doc.encoding();
    let unit = enc.unit();
    let mut content = bytes.len();
    if content >= unit && enc.prev_newline_end(bytes, content) == Some(content) {
        content -= unit;
        let cr: &[u8] = match enc {
            super::encoding::Encoding::Utf16Le => &[0x0D, 0],
            super::encoding::Encoding::Utf16Be => &[0, 0x0D],
            _ => &[0x0D],
        };
        if bytes[..content].ends_with(cr) {
            content -= unit;
        }
    }
    let mut cells = Vec::with_capacity(content);
    enc.for_each_char(&bytes[..content], |c, at| {
        let at = at as u32;
        match c {
            '\t' => {
                let n = TAB - cells.len() % TAB;
                cells.extend(std::iter::repeat_n(Cell { ch: ' ', at, synthetic: false }, n));
            }
            '\u{FEFF}' if cells.is_empty() => {} // a byte order mark
            c if c.is_control() => cells.push(Cell { ch: '·', at, synthetic: false }),
            ch => cells.push(Cell { ch, at, synthetic: false }),
        }
    });
    RowLayout { cells, content: content as u32, len: bytes.len() as u32, breaks: Vec::new() }
}

/// A row's text as shown (see [`layout`]).
pub fn display_text(doc: &Doc, bytes: &[u8]) -> Vec<char> {
    layout(doc, bytes).cells.into_iter().map(|c| c.ch).collect()
}

/// Screen lines a row of `chars` characters takes (`cols`: wrapping width).
pub fn screen_lines(chars: usize, cols: Option<usize>) -> usize {
    match cols {
        Some(c) if c > 0 => chars.div_ceil(c).max(1),
        _ => 1,
    }
}

/// The top of a text view: a row start, and with wrapping which of its
/// screen lines.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct TextPos {
    pub row: u64,
    pub sub: usize,
}

/// The bytes of the row starting at `row`.
pub fn row_bytes(doc: &mut Doc, row: u64) -> Result<Vec<u8>, Missing> {
    let end = doc.next_row(row)?.unwrap_or(doc.len());
    doc.bytes(row, end)
}

/// The text of the row starting at `row`.
pub fn row_text(doc: &mut Doc, row: u64) -> Result<Vec<char>, Missing> {
    let bytes = row_bytes(doc, row)?;
    Ok(display_text(doc, &bytes))
}

/// The layout of the row starting at `row`.
pub fn row_layout(doc: &mut Doc, row: u64) -> Result<Arc<RowLayout>, TextError> {
    let bytes = row_bytes(doc, row)?;
    let raw = layout(doc, &bytes);
    doc.format_layout(row, raw)
}

fn row_lines(doc: &mut Doc, row: u64, cols: Option<usize>) -> Result<usize, TextError> {
    if cols.is_none() && !doc.is_formatted() {
        return Ok(1);
    }
    Ok(row_layout(doc, row)?.lines(cols))
}

/// Where scrolling got to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Scrolled {
    pub pos: TextPos,
    /// Lines not scrolled yet, because `missing` has to be read first.
    pub left: i64,
    pub missing: Option<TextError>,
}

/// Moves `pos` by `delta` screen lines (down if positive), stopping at the
/// first and the last line. Where a block has to be read first, stops there.
pub fn scroll(doc: &mut Doc, mut pos: TextPos, mut delta: i64, cols: Option<usize>) -> Scrolled {
    let stop = |pos, left, m| Scrolled { pos, left, missing: Some(m) };
    while delta > 0 {
        let lines = match row_lines(doc, pos.row, cols) {
            Ok(n) => n,
            Err(m) => return stop(pos, delta, m.into()),
        };
        if pos.sub + 1 < lines {
            pos.sub += 1;
        } else {
            match doc.next_row(pos.row) {
                Ok(Some(next)) => pos = TextPos { row: next, sub: 0 },
                Ok(None) => break, // the last line
                Err(m) => return stop(pos, delta, m.into()),
            }
        }
        delta -= 1;
    }
    while delta < 0 {
        if pos.sub > 0 {
            pos.sub -= 1;
        } else {
            match doc.prev_row(pos.row) {
                Ok(Some(prev)) => match row_lines(doc, prev, cols) {
                    Ok(n) => pos = TextPos { row: prev, sub: n - 1 },
                    Err(m) => return stop(pos, delta, m.into()),
                },
                Ok(None) => break, // the first line
                Err(m) => return stop(pos, delta, m.into()),
            }
        }
        delta += 1;
    }
    Scrolled { pos, left: 0, missing: None }
}

/// The top that shows the end of the file at the bottom of `visible` lines.
pub fn last_page(doc: &mut Doc, visible: usize, cols: Option<usize>) -> Result<TextPos, TextError> {
    if doc.is_empty() {
        return Ok(TextPos::default());
    }
    let last = doc.row_start(doc.len() - 1)?;
    let lines = row_lines(doc, last, cols)?;
    let end = TextPos { row: last, sub: lines - 1 };
    let s = scroll(doc, end, 1 - visible.max(1) as i64, cols);
    match s.missing {
        None => Ok(s.pos),
        Some(m) => Err(m),
    }
}

/// Where `pos` is in rows from the top, for the scrollbar (see
/// [`Doc::row_pos`]); a wrapped row's screen lines divide it evenly.
pub fn position(doc: &mut Doc, pos: TextPos, cols: Option<usize>) -> f64 {
    let base = doc.row_pos(pos.row);
    if pos.sub == 0 {
        return base;
    }
    match row_lines(doc, pos.row, cols) {
        Ok(n) => base + pos.sub as f64 / n as f64,
        Err(_) => base,
    }
}

/// Where a cursor offset is on screen: the row and screen line it is on
/// (as a view's top would be), and its column in that line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Place {
    pub pos: TextPos,
    pub col: usize,
}

/// The row `x` is in, its layout, and `x` within it (at most its text's end).
fn locate(doc: &mut Doc, x: u64) -> Result<(u64, Arc<RowLayout>, u32), TextError> {
    let row = doc.row_start(x)?;
    let lay = row_layout(doc, row)?;
    let rel = ((x.saturating_sub(row)) as u32).min(lay.content);
    Ok((row, lay, rel))
}

/// Where the cursor at offset `x` is shown.
pub fn place(doc: &mut Doc, x: u64, cols: Option<usize>) -> Result<Place, TextError> {
    let (row, lay, rel) = locate(doc, x)?;
    let idx = lay.index_of(rel);
    let line = lay.line_of(idx, cols);
    let col = idx - lay.line_range(line, cols).start;
    Ok(Place { pos: TextPos { row, sub: line }, col })
}

/// The cursor offset at column `col` of screen line `pos` (the nearest
/// position on that line).
pub fn offset_in(doc: &mut Doc, pos: TextPos, col: usize, cols: Option<usize>) -> Result<u64, TextError> {
    let lay = row_layout(doc, pos.row)?;
    let range = lay.line_range(pos.sub, cols);
    let last = if range.end < lay.cells.len() { range.end.saturating_sub(1) } else { range.end };
    let idx = (range.start + col).min(last);
    Ok(pos.row + u64::from(lay.rel_at(idx)))
}

/// The cursor offset before `x` (on the line before, at the start of a line).
pub fn left(doc: &mut Doc, x: u64) -> Result<u64, TextError> {
    let (row, lay, rel) = locate(doc, x)?;
    if let Some(r) = lay.prev(rel) {
        return Ok(row + u64::from(r));
    }
    let Some(prev) = doc.prev_row(row)? else { return Ok(row + u64::from(lay.rel_at(0))) };
    let before = row_layout(doc, prev)?;
    // A row broken at a block's end has no line end: its end is this row's start.
    let end = if before.content == before.len { before.prev(before.content).unwrap_or(0) } else { before.content };
    Ok(prev + u64::from(end))
}

/// The cursor offset after `x` (on the next line, at the end of a line).
pub fn right(doc: &mut Doc, x: u64) -> Result<u64, TextError> {
    let (row, lay, rel) = locate(doc, x)?;
    if let Some(r) = lay.next(rel) {
        return Ok(row + u64::from(r));
    }
    Ok(match doc.next_row(row)? {
        Some(next) => next + u64::from(row_layout(doc, next)?.rel_at(0)),
        None => row + u64::from(rel),
    })
}

/// What a character is for moving by words: space, a word's (letters,
/// digits, `_`), or anything else (punctuation and symbols, each run of
/// them a word of its own).
fn class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

/// Ctrl+→: the start of the next word after `x` (past the word and the
/// spaces after it); at a line's end, the next line's start.
pub fn word_right(doc: &mut Doc, x: u64) -> Result<u64, TextError> {
    let (row, lay, rel) = locate(doc, x)?;
    let (cells, mut i) = (&lay.cells, lay.index_of(rel));
    if i >= cells.len() {
        return right(doc, x);
    }
    let k = class(cells[i].ch);
    if k != 0 {
        while i < cells.len() && class(cells[i].ch) == k {
            i += 1;
        }
    }
    while i < cells.len() && class(cells[i].ch) == 0 {
        i += 1;
    }
    Ok(row + u64::from(lay.rel_at(i)))
}

/// Ctrl+←: the start of the word before `x` (back over spaces, then the
/// word); at a line's start, the previous line's end.
pub fn word_left(doc: &mut Doc, x: u64) -> Result<u64, TextError> {
    let (row, lay, rel) = locate(doc, x)?;
    let (cells, mut i) = (&lay.cells, lay.index_of(rel));
    if i == 0 {
        return left(doc, x);
    }
    while i > 0 && class(cells[i - 1].ch) == 0 {
        i -= 1;
    }
    if i > 0 {
        let k = class(cells[i - 1].ch);
        while i > 0 && class(cells[i - 1].ch) == k {
            i -= 1;
        }
    }
    let result = row + u64::from(lay.rel_at(i));
    if result == x { left(doc, x) } else { Ok(result) }
}

/// The start and the end of the text of the line `x` is in.
pub fn line_bounds(doc: &mut Doc, x: u64) -> Result<(u64, u64), TextError> {
    let (row, lay, _) = locate(doc, x)?;
    Ok((row + u64::from(lay.rel_at(0)), row + u64::from(lay.content)))
}

/// The cursor offset `lines` screen lines below (above, if negative) `x`, at
/// column `goal` where the line is long enough.
pub fn vertical(doc: &mut Doc, x: u64, lines: i64, goal: usize, cols: Option<usize>) -> Result<u64, TextError> {
    let at = place(doc, x, cols)?;
    let s = scroll(doc, at.pos, lines, cols);
    if let Some(m) = s.missing {
        return Err(m);
    }
    // Down from the last line: to its end; up from the first: to its start.
    if s.pos == at.pos && lines != 0 {
        let (start, end) = line_bounds(doc, x)?;
        return Ok(if lines > 0 { end } else { start });
    }
    offset_in(doc, s.pos, goal, cols)
}

/// The end of the text of the file's last line.
pub fn end_of_text(doc: &mut Doc) -> Result<u64, TextError> {
    if doc.is_empty() {
        return Ok(0);
    }
    Ok(line_bounds(doc, doc.len() - 1)?.1)
}

#[cfg(test)]
mod tests {
    use super::super::doc::BLOCK;
    use super::super::encoding::Encoding;
    use super::*;

    fn doc_of(data: &[u8]) -> Doc {
        let mut d = Doc::new(data.len() as u64, Encoding::Utf8);
        for (b, chunk) in data.chunks(BLOCK).enumerate() {
            d.insert(b as u64, chunk.into());
        }
        d
    }

    #[test]
    fn shows_tabs_and_control_characters() {
        let d = doc_of(b"");
        let s: String = display_text(&d, b"a\tbc\td\x07\r\n").into_iter().collect();
        assert_eq!(s, "a   bc  d·");
        let s: String = display_text(&d, b"\xEF\xBB\xBFx").into_iter().collect();
        assert_eq!(s, "x");
        assert_eq!(screen_lines(0, Some(10)), 1);
        assert_eq!(screen_lines(25, Some(10)), 3);
        assert_eq!(screen_lines(25, None), 1);
    }

    #[test]
    fn lays_out_rows_with_byte_offsets() {
        let d = doc_of(b"");
        let lay = layout(&d, "a\té\r\n".as_bytes());
        let cells: Vec<(char, u32)> = lay.cells.iter().map(|c| (c.ch, c.at)).collect();
        assert_eq!(cells, [('a', 0), (' ', 1), (' ', 1), (' ', 1), ('é', 2)]);
        assert_eq!((lay.content, lay.len), (4, 6));
        assert_eq!(lay.index_of(1), 1);
        assert_eq!(lay.index_of(2), 4);
        assert_eq!(lay.index_of(4), 5);
        assert_eq!(lay.prev(4), Some(2));
        assert_eq!(lay.prev(2), Some(1), "over the tab at once");
        assert_eq!(lay.prev(0), None);
        assert_eq!(lay.next(1), Some(2));
        assert_eq!(lay.next(2), Some(4));
        assert_eq!(lay.next(4), None);
        let lay = layout(&d, b"\xEF\xBB\xBFhi");
        assert_eq!(lay.rel_at(0), 3, "the cursor starts after a byte order mark");
        assert_eq!(lay.line_of(8, Some(4)), 0);
        let full = layout(&d, b"abcdefgh\n");
        assert_eq!(full.line_of(8, Some(4)), 1, "the end of a full last line stays on it");
        assert_eq!(full.line_of(4, Some(4)), 1);
    }

    #[test]
    fn moves_the_cursor() {
        let data = b"one\r\n\ttwo\nthree3333\n";
        let mut d = doc_of(data);
        // ← →, across line ends.
        assert_eq!(right(&mut d, 0), Ok(1));
        assert_eq!(right(&mut d, 3), Ok(5), "past the line end");
        assert_eq!(left(&mut d, 5), Ok(3), "back before the line end");
        assert_eq!(right(&mut d, 5), Ok(6), "over the tab");
        assert_eq!(left(&mut d, 0), Ok(0));
        let end = end_of_text(&mut d).unwrap();
        assert_eq!(end, data.len() as u64 - 1);
        assert_eq!(right(&mut d, end), Ok(end), "the end stays");
        assert_eq!(line_bounds(&mut d, 7), Ok((5, 9)));
        // Where it is shown: the tab is 4 columns.
        assert_eq!(place(&mut d, 6, None), Ok(Place { pos: TextPos { row: 5, sub: 0 }, col: 4 }));
        // ↑ ↓ keep the column where they can.
        assert_eq!(vertical(&mut d, 1, 1, 1, None), Ok(5), "column 1 is in the tab: its start");
        assert_eq!(vertical(&mut d, 6, 1, 4, None), Ok(14));
        assert_eq!(vertical(&mut d, 14, -2, 4, None), Ok(3), "a short line: its end");
        assert_eq!(vertical(&mut d, 14, 1, 4, None), Ok(end), "down from the last line: its end");
        assert_eq!(vertical(&mut d, 2, -1, 2, None), Ok(0), "up from the first line: its start");
        // Wrapped at 4 columns, "three3333" takes three lines.
        let cols = Some(4);
        assert_eq!(place(&mut d, 14, cols), Ok(Place { pos: TextPos { row: 10, sub: 1 }, col: 0 }));
        assert_eq!(vertical(&mut d, 11, 1, 1, cols), Ok(15));
        assert_eq!(vertical(&mut d, 13, 1, 3, cols), Ok(17));
        assert_eq!(offset_in(&mut d, TextPos { row: 10, sub: 0 }, 9, cols), Ok(13), "the last cell of a line that wraps on");
    }

    #[test]
    fn moves_by_words() {
        let data = "one, two_2  (three)\n  four\n".as_bytes();
        let mut d = doc_of(data);
        let at = |s: &str| data.windows(s.len()).position(|w| w == s.as_bytes()).unwrap() as u64;
        let mut x = 0;
        let mut stops = vec![];
        loop {
            let n = word_right(&mut d, x).unwrap();
            if n == x {
                break;
            }
            stops.push(n);
            x = n;
        }
        let want = [at(","), at("two"), at("(t"), at("three"), at(")"), at("\n  "), at("\n  ") + 1, at("four"), at("four") + 4];
        assert_eq!(stops, want);
        // And back, to the same stops before them.
        let mut back = vec![];
        loop {
            let n = word_left(&mut d, x).unwrap();
            if n == x {
                break;
            }
            back.push(n);
            x = n;
        }
        assert_eq!(back, [at("four"), at("\n  ") + 1, at("\n  "), at(")"), at("three"), at("(t"), at("two"), at(","), 0]);
    }

    #[test]
    fn rows_broken_at_a_block_end() {
        let mut data = vec![b'x'; BLOCK + 10];
        data.extend_from_slice(b"\nend");
        let mut d = doc_of(&data);
        let b = BLOCK as u64;
        assert_eq!(d.row_start(b + 3), Ok(b), "the second block starts a row");
        assert_eq!(right(&mut d, b - 1), Ok(b));
        assert_eq!(left(&mut d, b), Ok(b - 1), "back into the row before, not stuck at its end");
    }

    #[test]
    fn scrolls_by_screen_lines() {
        let data = b"one\n0123456789abcdefghij\nthree\nfour\n";
        let mut d = doc_of(data);
        let top = TextPos::default();
        // Without wrapping: rows.
        assert_eq!(scroll(&mut d, top, 2, None).pos, TextPos { row: 25, sub: 0 });
        assert_eq!(scroll(&mut d, top, 99, None).pos, TextPos { row: 31, sub: 0 });
        assert_eq!(scroll(&mut d, TextPos { row: 31, sub: 0 }, -99, None).pos, top);
        // Wrapped at 8 columns the second row takes three lines.
        let cols = Some(8);
        assert_eq!(scroll(&mut d, top, 2, cols).pos, TextPos { row: 4, sub: 1 });
        assert_eq!(scroll(&mut d, top, 4, cols).pos, TextPos { row: 25, sub: 0 });
        assert_eq!(scroll(&mut d, TextPos { row: 25, sub: 0 }, -1, cols).pos, TextPos { row: 4, sub: 2 });
        // The last page of 3 lines starts with the second row's last line.
        assert_eq!(last_page(&mut d, 3, cols), Ok(TextPos { row: 4, sub: 2 }));
        assert_eq!(last_page(&mut d, 3, None), Ok(TextPos { row: 4, sub: 0 }));
        assert_eq!(last_page(&mut d, 100, None), Ok(top));
        let p = position(&mut d, TextPos { row: 4, sub: 1 }, cols);
        assert!((p - (1.0 + 1.0 / 3.0)).abs() < 1e-9);
    }

    #[test]
    fn stops_where_a_block_is_missing() {
        let line = "x".repeat(99) + "\n";
        let data = line.repeat(2000).into_bytes(); // ~3 blocks
        let mut d = Doc::new(data.len() as u64, Encoding::Utf8);
        d.insert(0, data[..BLOCK].into());
        let s = scroll(&mut d, TextPos::default(), 1000, None);
        assert_eq!(s.missing, Some(TextError::Read(Missing(1))));
        assert_eq!(s.pos.row, 655 * 100, "got as far as block 0 allows");
        assert_eq!(s.left, 1000 - 655);
        d.insert(1, data[BLOCK..2 * BLOCK].into());
        let s = scroll(&mut d, s.pos, s.left, None);
        assert_eq!((s.pos.row, s.missing), (1000 * 100, None), "and on from there");
        assert_eq!(last_page(&mut d, 10, None), Err(TextError::Read(Missing(3))));
    }
}
