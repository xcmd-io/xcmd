//! Text encodings the viewer reads: where lines end, and decoding.
//!
//! Newlines are found with `memchr`, at several GB/s. For UTF-16 a `0x0A`
//! byte is a newline only as the right half of a code unit `U+000A`, so the
//! hits are checked (U+010A would otherwise end a line in UTF-16LE).

use memchr::{memchr, memchr_iter, memrchr};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Encoding {
    #[default]
    Utf8,
    Utf16Le,
    Utf16Be,
    /// Windows-1252 (Latin-1 with printable characters in 0x80–0x9F): the
    /// fallback for text that isn't valid UTF-8. Every byte is a character.
    Windows1252,
}

impl Encoding {
    pub fn label(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf16Le => "UTF-16 LE",
            Encoding::Utf16Be => "UTF-16 BE",
            Encoding::Windows1252 => "Windows-1252",
        }
    }

    /// Bytes per code unit. Offsets where lines start are multiples of it.
    pub fn unit(self) -> usize {
        match self {
            Encoding::Utf16Le | Encoding::Utf16Be => 2,
            _ => 1,
        }
    }

    /// Is there a newline whose `0x0A` byte is at `i`? Returns the offset just
    /// after the newline. `data` starts at an offset aligned to the unit.
    fn newline_at(self, data: &[u8], i: usize) -> Option<usize> {
        match self {
            Encoding::Utf16Le => (i.is_multiple_of(2) && data.get(i + 1) == Some(&0)).then_some(i + 2),
            Encoding::Utf16Be => (!i.is_multiple_of(2) && data[i - 1] == 0).then_some(i + 1),
            _ => Some(i + 1),
        }
    }

    /// The end of the first newline that starts at or after `from`.
    pub fn next_newline_end(self, data: &[u8], from: usize) -> Option<usize> {
        let mut at = from;
        while at < data.len() {
            let i = at + memchr(b'\n', &data[at..])?;
            if let Some(end) = self.newline_at(data, i) {
                if end - self.unit() >= from {
                    return Some(end);
                }
            }
            at = i + 1;
        }
        None
    }

    /// The end of the last newline that lies wholly in `data[..before]`.
    pub fn prev_newline_end(self, data: &[u8], before: usize) -> Option<usize> {
        let mut upto = before.min(data.len());
        while upto > 0 {
            let i = memrchr(b'\n', &data[..upto])?;
            if let Some(end) = self.newline_at(data, i) {
                if end <= before {
                    return Some(end);
                }
            }
            upto = i;
        }
        None
    }

    /// How many newlines `data` holds.
    pub fn count_newlines(self, data: &[u8]) -> u32 {
        match self {
            Encoding::Utf8 | Encoding::Windows1252 => memchr_iter(b'\n', data).count() as u32,
            _ => memchr_iter(b'\n', data).filter(|&i| self.newline_at(data, i).is_some()).count() as u32,
        }
    }

    /// Decodes a line (or part of one) for display: invalid sequences become
    /// U+FFFD; a line end (`\n`, `\r\n`) is dropped.
    pub fn decode_line(self, bytes: &[u8]) -> String {
        let mut s = match self {
            Encoding::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
            Encoding::Windows1252 => bytes.iter().map(|&b| windows_1252(b)).collect(),
            Encoding::Utf16Le | Encoding::Utf16Be => {
                let le = self == Encoding::Utf16Le;
                let units = bytes.chunks_exact(2).map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) });
                char::decode_utf16(units).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
            }
        };
        if s.ends_with('\n') {
            s.pop();
            if s.ends_with('\r') {
                s.pop();
            }
        }
        s
    }
}

/// The character a Windows-1252 byte stands for.
pub fn windows_1252(b: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž', '\u{8F}', //
        '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9D}', 'ž', 'Ÿ',
    ];
    match b {
        0x80..=0x9F => HIGH[(b - 0x80) as usize],
        _ => b as char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str, le: bool) -> Vec<u8> {
        s.encode_utf16().flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() }).collect()
    }

    #[test]
    fn newlines_in_utf8() {
        let e = Encoding::Utf8;
        let d = b"ab\ncd\n\nx";
        assert_eq!(e.count_newlines(d), 3);
        assert_eq!(e.next_newline_end(d, 0), Some(3));
        assert_eq!(e.next_newline_end(d, 3), Some(6));
        assert_eq!(e.next_newline_end(d, 6), Some(7));
        assert_eq!(e.next_newline_end(d, 7), None);
        assert_eq!(e.prev_newline_end(d, 8), Some(7));
        assert_eq!(e.prev_newline_end(d, 6), Some(6));
        assert_eq!(e.prev_newline_end(d, 5), Some(3));
        assert_eq!(e.prev_newline_end(d, 2), None);
    }

    #[test]
    fn newlines_in_utf16_need_a_whole_code_unit() {
        // U+010A is 0A 01 in UTF-16LE: not a newline.
        let le = utf16("aĊb\nc", true);
        let e = Encoding::Utf16Le;
        assert_eq!(e.count_newlines(&le), 1);
        assert_eq!(e.next_newline_end(&le, 0), Some(8));
        assert_eq!(e.prev_newline_end(&le, le.len()), Some(8));
        assert_eq!(e.prev_newline_end(&le, 7), None);
        assert_eq!(e.decode_line(&le[..8]), "aĊb");
        // U+0A00 is 0A 00 in UTF-16BE, at an even offset: not a newline.
        let be = utf16("a\u{A00}b\r\nc", false);
        let e = Encoding::Utf16Be;
        assert_eq!(e.count_newlines(&be), 1);
        assert_eq!(e.next_newline_end(&be, 0), Some(10));
        assert_eq!(e.decode_line(&be[..10]), "a\u{A00}b");
    }

    #[test]
    fn decodes_lines() {
        assert_eq!(Encoding::Utf8.decode_line(b"caf\xc3\xa9\r\n"), "café");
        assert_eq!(Encoding::Utf8.decode_line(b"bad \xff"), "bad \u{FFFD}");
        assert_eq!(Encoding::Windows1252.decode_line(b"\x80 caf\xe9\n"), "€ café");
    }
}
