//! Scrolling through text: where the top of the view is, moving it by
//! lines, and the lines on screen. With wrapping on, a row (a line of the
//! file) takes as many screen lines as its text needs at the view's width.
//!
//! Text is shown in a monospaced font: a line wraps after `cols` characters,
//! and a tab moves to the next multiple of [`TAB`] columns.

use super::doc::{Doc, Missing};

/// Columns between tab stops.
pub const TAB: usize = 4;

/// A row's text as shown: tabs expanded, other control characters as `·`.
pub fn display_text(doc: &Doc, bytes: &[u8]) -> Vec<char> {
    let mut out = Vec::with_capacity(bytes.len());
    for c in doc.encoding().decode_line(bytes).chars() {
        match c {
            '\t' => {
                let n = TAB - out.len() % TAB;
                out.extend(std::iter::repeat_n(' ', n));
            }
            '\u{FEFF}' if out.is_empty() => {} // a byte order mark
            c if c.is_control() => out.push('·'),
            c => out.push(c),
        }
    }
    out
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

fn row_lines(doc: &mut Doc, row: u64, cols: Option<usize>) -> Result<usize, Missing> {
    if cols.is_none() {
        return Ok(1);
    }
    Ok(screen_lines(row_text(doc, row)?.len(), cols))
}

/// Where scrolling got to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Scrolled {
    pub pos: TextPos,
    /// Lines not scrolled yet, because `missing` has to be read first.
    pub left: i64,
    pub missing: Option<Missing>,
}

/// Moves `pos` by `delta` screen lines (down if positive), stopping at the
/// first and the last line. Where a block has to be read first, stops there.
pub fn scroll(doc: &mut Doc, mut pos: TextPos, mut delta: i64, cols: Option<usize>) -> Scrolled {
    let stop = |pos, left, m| Scrolled { pos, left, missing: Some(m) };
    while delta > 0 {
        let lines = match row_lines(doc, pos.row, cols) {
            Ok(n) => n,
            Err(m) => return stop(pos, delta, m),
        };
        if pos.sub + 1 < lines {
            pos.sub += 1;
        } else {
            match doc.next_row(pos.row) {
                Ok(Some(next)) => pos = TextPos { row: next, sub: 0 },
                Ok(None) => break, // the last line
                Err(m) => return stop(pos, delta, m),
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
                    Err(m) => return stop(pos, delta, m),
                },
                Ok(None) => break, // the first line
                Err(m) => return stop(pos, delta, m),
            }
        }
        delta += 1;
    }
    Scrolled { pos, left: 0, missing: None }
}

/// The top that shows the end of the file at the bottom of `visible` lines.
pub fn last_page(doc: &mut Doc, visible: usize, cols: Option<usize>) -> Result<TextPos, Missing> {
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
        assert_eq!(s.missing, Some(Missing(1)));
        assert_eq!(s.pos.row, 655 * 100, "got as far as block 0 allows");
        assert_eq!(s.left, 1000 - 655);
        d.insert(1, data[BLOCK..2 * BLOCK].into());
        let s = scroll(&mut d, s.pos, s.left, None);
        assert_eq!((s.pos.row, s.missing), (1000 * 100, None), "and on from there");
        assert_eq!(last_page(&mut d, 10, None), Err(Missing(3)));
    }
}
