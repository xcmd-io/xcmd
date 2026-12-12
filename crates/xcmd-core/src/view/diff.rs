//! Background diff snapshots. Display lines retain their original source positions.

use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use similar::{capture_diff_slices, capture_diff_slices_deadline, Algorithm, DiffTag};

use super::{
    doc::{Doc, BLOCK},
    encoding::Encoding,
    format::FormatKind,
    source::ByteSource,
    text::{self, TextError, TextPos},
};

#[derive(Debug)]
pub struct Line {
    pub text: String,
    pub chars: usize,
    pub pos: TextPos,
    pub from: u64,
    pub to: u64,
    pub terminated: bool,
    /// Characters in its line end (1: `\n`, 2: `\r\n`; 0: none, or a line
    /// broken at a block's end).
    pub ending: u8,
}

/// What doesn't count as a difference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Options {
    /// `CRLF` and `LF` are the same.
    pub ignore_line_ends: bool,
    /// Spaces and tabs don't count (anywhere in a line).
    pub ignore_whitespace: bool,
    pub ignore_case: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { ignore_line_ends: true, ignore_whitespace: false, ignore_case: false }
    }
}

/// How many rows are the same, changed, only on the left (deleted) and only
/// on the right (new).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub same: usize,
    pub changed: usize,
    pub deleted: usize,
    pub new: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pair {
    pub sides: [Option<usize>; 2],
    pub equal: bool,
    /// Two changed lines alike enough to be paired: which of
    /// [`Diff::words`] says what changed in them.
    pub words: Option<u32>,
}

/// The characters (`[from, to)` in [`Line::text`]) that changed in two
/// paired lines, on each side.
pub type Words = [Vec<Range<usize>>; 2];

/// Lines of a changed block are paired by how alike they are only when
/// the block is no bigger than this (its lines on the left × on the right);
/// in bigger ones, in order.
const MAX_PAIRING: usize = 2500;
/// How alike two lines must be to be paired: the share of their
/// characters in words they have in common.
const ALIKE: f32 = 0.5;
/// Lines longer than this (in characters) aren't compared word by word.
const MAX_WORDS_LINE: usize = 1000;

/// How long finding the fewest differences may take. Past it (huge files
/// that are mostly different), the rest is paired up roughly: still a
/// correct diff, just not the smallest, and it is marked `coarse`.
pub const DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);

pub struct Diff {
    pub lines: [Vec<Line>; 2],
    pub pairs: Vec<Pair>,
    /// What changed in paired lines (see [`Pair::words`]).
    pub words: Vec<Words>,
    /// The deadline passed: the differences shown may not be the fewest.
    pub coarse: bool,
}

impl Diff {
    pub fn new(lines: [Vec<Line>; 2]) -> Self {
        Self::with_options(lines, Options::default())
    }

    /// Compares the lines as `opts` says.
    pub fn with_options(lines: [Vec<Line>; 2], opts: Options) -> Self {
        fn key<'a>(l: &'a Line, opts: &Options) -> (std::borrow::Cow<'a, str>, bool, u8) {
            let mut text = std::borrow::Cow::Borrowed(l.text.as_str());
            if opts.ignore_whitespace && text.contains(char::is_whitespace) {
                text = std::borrow::Cow::Owned(text.chars().filter(|c| !c.is_whitespace()).collect());
            }
            if opts.ignore_case && text.chars().any(char::is_uppercase) {
                text = std::borrow::Cow::Owned(text.to_lowercase());
            }
            (text, l.terminated, if opts.ignore_line_ends { 0 } else { l.ending })
        }
        let keys = lines.each_ref().map(|side| side.iter().map(|l| key(l, &opts)).collect::<Vec<_>>());
        let mut pairs = Vec::new();
        let mut words = Vec::new();
        let deadline = std::time::Instant::now() + DEADLINE;
        let ops = capture_diff_slices_deadline(Algorithm::Patience, &keys[0], &keys[1], Some(deadline));
        let coarse = std::time::Instant::now() >= deadline;
        for op in ops {
            let (a, b) = (op.old_range(), op.new_range());
            if op.tag() == DiffTag::Equal {
                pairs.extend(a.zip(b).map(|(i, j)| Pair { sides: [Some(i), Some(j)], equal: true, words: None }));
            } else {
                // Past the deadline, changed lines aren't compared word by word.
                let by_words = std::time::Instant::now() < deadline;
                block(&lines, a, b, &opts, by_words, &mut pairs, &mut words);
            }
        }
        Self { lines, pairs, words, coarse }
    }

    /// What changed in a row's line on `side`, if it is paired.
    pub fn changed_words(&self, pair: &Pair, side: usize) -> &[Range<usize>] {
        pair.words.and_then(|w| self.words.get(w as usize)).map_or(&[], |w| &w[side])
    }

    pub fn counts(&self) -> Counts {
        let mut n = Counts::default();
        for p in &self.pairs {
            match (p.equal, p.sides) {
                (true, _) => n.same += 1,
                (false, [Some(_), Some(_)]) => n.changed += 1,
                (false, [Some(_), None]) => n.deleted += 1,
                (false, _) => n.new += 1,
            }
        }
        n
    }

    pub fn rows(&self, inline: bool) -> Vec<Pair> {
        if !inline {
            return self.pairs.clone();
        }
        let mut rows = Vec::new();
        let mut at = 0;
        while at < self.pairs.len() {
            if self.pairs[at].equal {
                rows.push(self.pairs[at]);
                at += 1;
            } else {
                let end = at + self.pairs[at..].iter().take_while(|p| !p.equal).count();
                for side in 0..2 {
                    for pair in &self.pairs[at..end] {
                        if let Some(i) = pair.sides[side] {
                            let mut sides = [None; 2];
                            sides[side] = Some(i);
                            rows.push(Pair { sides, ..*pair });
                        }
                    }
                }
                at = end;
            }
        }
        rows
    }
}

/// The rows of a changed block: lines `ar` on the left replaced by lines
/// `br` on the right. Lines alike enough are paired (what changed in them
/// marked); the others are next to each other as long as both sides have
/// some, then on their own side.
fn block(
    lines: &[Vec<Line>; 2],
    ar: Range<usize>,
    br: Range<usize>,
    opts: &Options,
    by_words: bool,
    pairs: &mut Vec<Pair>,
    words: &mut Vec<Words>,
) {
    let (n, m) = (ar.len(), br.len());
    let text = |side: usize, i: usize| lines[side][i].text.as_str();
    // The lines paired (from the block's start), and what changed in them.
    let mut alike: Vec<(usize, usize, Words)> = Vec::new();
    if n > 0 && m > 0 && by_words {
        if n * m <= MAX_PAIRING {
            // The pairing that keeps the most likeness, in order (as a diff,
            // with likeness as the score).
            let mut found: HashMap<(usize, usize), (f32, Words)> = HashMap::new();
            for x in 0..n {
                for y in 0..m {
                    if let Some(w) = word_diff(text(0, ar.start + x), text(1, br.start + y), opts).filter(|w| w.0 >= ALIKE) {
                        found.insert((x, y), w);
                    }
                }
            }
            let mut score = vec![vec![0f32; m + 1]; n + 1];
            for x in (0..n).rev() {
                for y in (0..m).rev() {
                    let take = found.get(&(x, y)).map_or(f32::MIN, |w| w.0 + score[x + 1][y + 1]);
                    score[x][y] = take.max(score[x + 1][y]).max(score[x][y + 1]);
                }
            }
            let (mut x, mut y) = (0, 0);
            while x < n && y < m {
                let here = score[x][y];
                if let Some(w) = found.remove(&(x, y)).filter(|w| w.0 + score[x + 1][y + 1] >= here) {
                    alike.push((x, y, w.1));
                    (x, y) = (x + 1, y + 1);
                } else if score[x + 1][y] >= here {
                    x += 1;
                } else {
                    y += 1;
                }
            }
        } else {
            for k in 0..n.min(m) {
                if let Some(w) = word_diff(text(0, ar.start + k), text(1, br.start + k), opts).filter(|w| w.0 >= ALIKE) {
                    alike.push((k, k, w.1));
                }
            }
        }
    }
    let fill = |x0: usize, x1: usize, y0: usize, y1: usize, pairs: &mut Vec<Pair>| {
        let (k, l) = (x1 - x0, y1 - y0);
        for t in 0..k.max(l) {
            let sides = [(t < k).then_some(ar.start + x0 + t), (t < l).then_some(br.start + y0 + t)];
            pairs.push(Pair { sides, equal: false, words: None });
        }
    };
    let (mut x, mut y) = (0, 0);
    for (px, py, w) in alike {
        fill(x, px, y, py, pairs);
        pairs.push(Pair { sides: [Some(ar.start + px), Some(br.start + py)], equal: false, words: Some(words.len() as u32) });
        words.push(w);
        (x, y) = (px + 1, py + 1);
    }
    fill(x, n, y, m, pairs);
}

/// A line cut into words (in characters): runs of letters, digits and
/// `_`, runs of whitespace (marked `true`), and every other character on
/// its own.
fn split_words(line: &str) -> Vec<(Range<usize>, bool)> {
    #[derive(PartialEq, Clone, Copy)]
    enum Class {
        Word,
        Space,
        Other,
    }
    let class = |c: char| {
        if c.is_alphanumeric() || c == '_' {
            Class::Word
        } else if c.is_whitespace() {
            Class::Space
        } else {
            Class::Other
        }
    };
    let mut out: Vec<(Range<usize>, bool)> = Vec::new();
    let mut last = None;
    for (i, c) in line.chars().enumerate() {
        let k = class(c);
        match out.last_mut() {
            Some((r, _)) if last == Some(k) && k != Class::Other => r.end = i + 1,
            _ => out.push((i..i + 1, k == Class::Space)),
        }
        last = Some(k);
    }
    out
}

/// Two lines compared word by word: how alike they are (the share of
/// their characters, not counting whitespace, in words they have in
/// common, 0 to 1), and the characters that differ on each side.
/// `None`: a line too long for it.
fn word_diff(a: &str, b: &str, opts: &Options) -> Option<(f32, Words)> {
    let (ca, cb): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if ca.len() > MAX_WORDS_LINE || cb.len() > MAX_WORDS_LINE {
        return None;
    }
    // Whitespace ignored: not compared (nor marked) at all.
    let keep = |w: &(Range<usize>, bool)| !(opts.ignore_whitespace && w.1);
    let wa: Vec<_> = split_words(a).into_iter().filter(keep).collect();
    let wb: Vec<_> = split_words(b).into_iter().filter(keep).collect();
    let mut ids: HashMap<String, u32> = HashMap::new();
    let mut intern = |chars: &[char]| {
        let s: String = chars.iter().collect();
        let key = if opts.ignore_case { s.to_lowercase() } else { s };
        let n = ids.len() as u32;
        *ids.entry(key).or_insert(n)
    };
    let ia: Vec<u32> = wa.iter().map(|(r, _)| intern(&ca[r.clone()])).collect();
    let ib: Vec<u32> = wb.iter().map(|(r, _)| intern(&cb[r.clone()])).collect();
    let mut kept = [vec![false; wa.len()], vec![false; wb.len()]];
    for op in capture_diff_slices(Algorithm::Myers, &ia, &ib) {
        if op.tag() == DiffTag::Equal {
            for (i, j) in op.old_range().zip(op.new_range()) {
                kept[0][i] = true;
                kept[1][j] = true;
            }
        }
    }
    let count = |ws: &[(Range<usize>, bool)], only: Option<&[bool]>| -> usize {
        ws.iter().enumerate().filter(|(i, w)| !w.1 && only.is_none_or(|k| k[*i])).map(|(_, w)| w.0.len()).sum()
    };
    let total = count(&wa, None) + count(&wb, None);
    let common = count(&wa, Some(&kept[0])) + count(&wb, Some(&kept[1]));
    let likeness = if total == 0 { 1.0 } else { common as f32 / total as f32 };
    let ranges = |chars: &[char], ws: &[(Range<usize>, bool)], k: &[bool]| {
        let mut out: Vec<Range<usize>> = Vec::new();
        for (w, _) in ws.iter().zip(k).filter(|(_, k)| !**k) {
            match out.last_mut() {
                // Words with nothing but whitespace between them make one
                // range (easier to read than many small ones).
                Some(last) if chars[last.end..w.0.start].iter().all(|c| c.is_whitespace()) => last.end = w.0.end,
                _ => out.push(w.0.clone()),
            }
        }
        out
    };
    Some((likeness, [ranges(&ca, &wa, &kept[0]), ranges(&cb, &wb, &kept[1])]))
}

fn cancelled(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "Comparison cancelled"))
    } else {
        Ok(())
    }
}

fn read_block(source: &mut dyn ByteSource, doc: &mut Doc, block: u64, cancel: &AtomicBool) -> io::Result<()> {
    let start = block * BLOCK as u64;
    let len = (source.len() - start).min(BLOCK as u64) as usize;
    let mut bytes = vec![0; len];
    let mut read = 0;
    while read < len {
        cancelled(cancel)?;
        let n = source.read_at(start + read as u64, &mut bytes[read..])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "File changed while comparing"));
        }
        read += n;
    }
    doc.insert(block, bytes.into());
    Ok(())
}

pub fn snapshot(
    source: &mut dyn ByteSource,
    encoding: Encoding,
    format: Option<FormatKind>,
    hex: bool,
    cancel: &AtomicBool,
) -> io::Result<Vec<Line>> {
    let mut doc = Doc::new(source.len(), encoding);
    let mut lines = Vec::new();
    let mut row = 0;
    while row < doc.len() {
        cancelled(cancel)?;
        doc.begin_format_frame(format);
        if hex {
            let end = (row + 16).min(doc.len());
            let bytes = loop {
                match doc.bytes(row, end) {
                    Ok(bytes) => break bytes,
                    Err(missing) => read_block(source, &mut doc, missing.0, cancel)?,
                }
            };
            let mut text = bytes.iter().map(|b| format!("{b:02X} ")).collect::<String>();
            text.push_str(&" ".repeat((16 - bytes.len()) * 3));
            text.push(' ');
            text.extend(bytes.iter().map(|&b| if (32..127).contains(&b) { b as char } else { '·' }));
            lines.push(Line { chars: text.chars().count(), text, pos: TextPos { row, sub: 0 }, from: row, to: end, terminated: false, ending: 0 });
            row = end;
            continue;
        }
        let layout = loop {
            match text::row_layout(&mut doc, row) {
                Ok(layout) => break layout,
                Err(TextError::Read(missing)) => read_block(source, &mut doc, missing.0, cancel)?,
                Err(TextError::Pending) => {
                    cancelled(cancel)?;
                    doc.begin_format_frame(format);
                }
            }
        };
        let last = layout.lines(None).saturating_sub(1);
        // (Its line end in characters: the same in UTF-8 and UTF-16.)
        let ending = ((layout.len - layout.content) as usize / encoding.unit().max(1)).min(2) as u8;
        for sub in 0..layout.lines(None) {
            let range = layout.line_range(sub, None);
            let from = row + u64::from(layout.rel_at(range.start));
            let to = row + u64::from(if range.end == layout.cells.len() { layout.content } else { layout.rel_at(range.end) });
            lines.push(Line {
                text: layout.cells[range.clone()].iter().map(|c| c.ch).collect(),
                chars: range.len(),
                pos: TextPos { row, sub },
                from,
                to,
                terminated: sub + 1 < layout.lines(None) || layout.content < layout.len,
                ending: if sub == last { ending } else { 0 },
            });
        }
        let next = loop {
            match doc.next_row(row) {
                Ok(next) => break next,
                Err(missing) => read_block(source, &mut doc, missing.0, cancel)?,
            }
        };
        match next {
            Some(next) => row = next,
            None => break,
        }
    }
    Ok(lines)
}

#[cfg(test)]
// Lists of changed ranges with one range in them are meant.
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::super::source::LocalFile;
    use super::*;
    use std::io::Write;

    fn lines(text: &str, format: Option<FormatKind>, hex: bool) -> Vec<Line> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        let mut source = LocalFile::open(file.path()).unwrap();
        snapshot(&mut source, Encoding::Utf8, format, hex, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn aligns_insertions_and_groups_inline_replacements() {
        let diff = Diff::new([lines("a\nb\nc\n", None, false), lines("a\nnew\nB\nc\n", None, false)]);
        assert_eq!(
            diff.pairs,
            [
                Pair { sides: [Some(0), Some(0)], equal: true, words: None },
                Pair { sides: [Some(1), Some(1)], equal: false, words: None },
                Pair { sides: [None, Some(2)], equal: false, words: None },
                Pair { sides: [Some(2), Some(3)], equal: true, words: None },
            ]
        );
        let inline = diff.rows(true);
        assert_eq!(inline[1].sides, [Some(1), None]);
        assert_eq!(inline[2].sides, [None, Some(1)]);
        assert_eq!(inline[3].sides, [None, Some(2)]);
    }

    #[test]
    fn formatting_is_used_for_comparison_but_source_offsets_are_kept() {
        let a = "{\"a\":1,\"b\":2}\n";
        let b = "{\n  \"a\":1,\n  \"b\":2\n}\n";
        assert!(Diff::new([lines(a, None, false), lines(b, None, false)]).pairs.iter().any(|p| !p.equal));
        let diff = Diff::new([lines(a, Some(FormatKind::Json), false), lines(b, Some(FormatKind::Json), false)]);
        assert!(diff.pairs.iter().all(|p| p.equal));
        assert_eq!(diff.lines[0][1].from, 1);
        assert_eq!(diff.lines[1][1].pos.row, 2);
        assert!(!Diff::new([lines("x", None, false), lines("x\n", None, false)]).pairs[0].equal);
    }

    #[test]
    fn snapshots_read_multiple_blocks_and_preserve_utf16_positions() {
        let value = "same\n".repeat(BLOCK / 5 + 1) + "\u{20ac}\n";
        let bytes: Vec<_> = value.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&bytes).unwrap();
        let mut source = LocalFile::open(file.path()).unwrap();
        let utf16 = snapshot(&mut source, Encoding::Utf16Le, None, false, &AtomicBool::new(false)).unwrap();
        let diff = Diff::new([lines(&value, None, false), utf16]);
        assert!(diff.pairs.iter().all(|p| p.equal));
        let last = diff.lines[1].last().unwrap();
        assert_eq!(last.text, "\u{20ac}");
        assert_eq!(last.from, bytes.len() as u64 - 4);
        assert_eq!(last.to, bytes.len() as u64 - 2);
    }

    #[test]
    fn alike_lines_are_paired_and_their_changed_words_marked() {
        let a = "first line\nlet total = price * count;\nend\n";
        let b = "something else entirely\nlet total = price * amount;\nend\n";
        let diff = Diff::new([lines(a, None, false), lines(b, None, false)]);
        // Not alike: next to each other, nothing marked; alike: paired.
        assert_eq!(diff.pairs[0], Pair { sides: [Some(0), Some(0)], equal: false, words: None });
        assert_eq!(diff.pairs[1].sides, [Some(1), Some(1)]);
        assert_eq!(diff.changed_words(&diff.pairs[1], 0), [20..25]);
        assert_eq!(diff.changed_words(&diff.pairs[1], 1), [20..26]);
        assert!(diff.pairs[2].equal);
        // A line inserted before an alike one: paired with the right one,
        // the other on its own side.
        let diff = Diff::new([lines("x = 1\n", None, false), lines("new stuff here\nx = 2\n", None, false)]);
        assert_eq!(diff.pairs.iter().map(|p| p.sides).collect::<Vec<_>>(), [[None, Some(0)], [Some(0), Some(1)]]);
        assert_eq!(diff.changed_words(&diff.pairs[1], 0), [4..5]);
        // Inline, each side's row keeps what changed in it.
        let inline = diff.rows(true);
        assert_eq!(diff.changed_words(&inline[0], 0), [4..5]);
        assert_eq!(diff.changed_words(&inline[2], 1), [4..5]);
    }

    #[test]
    fn words_follow_the_options() {
        let o = Options::default();
        let (likeness, ranges) = word_diff("Foo  bar", "foo bar", &o).unwrap();
        assert_eq!(ranges, [vec![0..5], vec![0..4]]);
        assert!(likeness < 1.0);
        let all = Options { ignore_case: true, ignore_whitespace: true, ..o };
        assert_eq!(word_diff("Foo  bar", "foo bar", &all).unwrap(), (1.0, [vec![], vec![]]));
        // Characters, not bytes.
        assert_eq!(word_diff("é = 1", "é = 2", &o).unwrap().1, [vec![4..5], vec![4..5]]);
        assert!(word_diff(&"x".repeat(MAX_WORDS_LINE + 1), "x", &o).is_none());
    }

    #[test]
    fn options_and_counts() {
        let a = "Hello  World\r\nsame\r\ngone\r\n";
        let b = "hello world\nsame\n";
        let diff = Diff::new([lines(a, None, false), lines(b, None, false)]);
        assert_eq!(diff.counts(), Counts { same: 1, changed: 1, deleted: 1, new: 0 });
        let all = Options { ignore_line_ends: true, ignore_whitespace: true, ignore_case: true };
        let diff = Diff::with_options([lines(a, None, false), lines(b, None, false)], all);
        assert_eq!(diff.counts(), Counts { same: 2, changed: 0, deleted: 1, new: 0 });
        // Line ends counted: CRLF and LF lines differ.
        let ends = Options { ignore_line_ends: false, ..all };
        let diff = Diff::with_options([lines(a, None, false), lines(b, None, false)], ends);
        assert_eq!(diff.counts().same, 0);
        assert_eq!(lines("x\r\ny\nz", None, false).iter().map(|l| l.ending).collect::<Vec<_>>(), [2, 1, 0]);
    }

    #[test]
    fn hex_and_missing_sides_and_cancellation() {
        let diff = Diff::new([vec![], lines("abc", None, true)]);
        assert_eq!(diff.pairs[0].sides, [None, Some(0)]);
        assert!(diff.lines[1][0].text.starts_with("61 62 63"));
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"abc").unwrap();
        let mut source = LocalFile::open(file.path()).unwrap();
        assert_eq!(
            snapshot(&mut source, Encoding::Utf8, None, false, &AtomicBool::new(true)).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }
}
