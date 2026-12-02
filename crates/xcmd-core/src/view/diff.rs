//! Background diff snapshots. Display lines retain their original source positions.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use similar::{capture_diff_slices_deadline, Algorithm, DiffTag};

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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pair {
    pub sides: [Option<usize>; 2],
    pub equal: bool,
}

pub struct Diff {
    pub lines: [Vec<Line>; 2],
    pub pairs: Vec<Pair>,
}

impl Diff {
    pub fn new(lines: [Vec<Line>; 2]) -> Self {
        let keys = lines.each_ref().map(|side| side.iter().map(|l| (l.text.as_str(), l.terminated)).collect::<Vec<_>>());
        let mut pairs = Vec::new();
        for op in capture_diff_slices_deadline(
            Algorithm::Patience,
            &keys[0],
            &keys[1],
            Some(std::time::Instant::now() + std::time::Duration::from_secs(3)),
        ) {
            let a = op.old_range();
            let b = op.new_range();
            let equal = op.tag() == DiffTag::Equal;
            for i in 0..a.len().max(b.len()) {
                pairs.push(Pair { sides: [a.clone().nth(i), b.clone().nth(i)], equal });
            }
        }
        Self { lines, pairs }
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
                            rows.push(Pair { sides, equal: false });
                        }
                    }
                }
                at = end;
            }
        }
        rows
    }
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
            lines.push(Line { chars: text.chars().count(), text, pos: TextPos { row, sub: 0 }, from: row, to: end, terminated: false });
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
                Pair { sides: [Some(0), Some(0)], equal: true },
                Pair { sides: [Some(1), Some(1)], equal: false },
                Pair { sides: [None, Some(2)], equal: false },
                Pair { sides: [Some(2), Some(3)], equal: true },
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
