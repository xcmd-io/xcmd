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
    // Chosen by hand only (see `ALL`): one byte, one character.
    /// Central European (Windows).
    Windows1250,
    /// Cyrillic (Windows).
    Windows1251,
    /// Central European (ISO).
    Iso8859_2,
    /// Central European (DOS).
    Cp852,
    /// The original IBM PC (DOS).
    Cp437,
    /// Russian (KOI8-R).
    Koi8R,
}

/// The encodings a file can be read in, in the order the viewer offers them.
pub const ALL: [Encoding; 10] = [
    Encoding::Utf8,
    Encoding::Utf16Le,
    Encoding::Utf16Be,
    Encoding::Windows1252,
    Encoding::Windows1250,
    Encoding::Iso8859_2,
    Encoding::Cp852,
    Encoding::Windows1251,
    Encoding::Koi8R,
    Encoding::Cp437,
];

impl Encoding {
    pub fn label(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf16Le => "UTF-16 LE",
            Encoding::Utf16Be => "UTF-16 BE",
            Encoding::Windows1252 => "Windows-1252",
            Encoding::Windows1250 => "Windows-1250",
            Encoding::Windows1251 => "Windows-1251",
            Encoding::Iso8859_2 => "ISO-8859-2",
            Encoding::Cp852 => "DOS 852",
            Encoding::Cp437 => "DOS 437",
            Encoding::Koi8R => "KOI8-R",
        }
    }

    /// What it is for, for the menu ("Central European").
    pub fn description(self) -> &'static str {
        match self {
            Encoding::Utf8 => "Unicode",
            Encoding::Utf16Le | Encoding::Utf16Be => "Unicode, two bytes a character",
            Encoding::Windows1252 => "Western",
            Encoding::Windows1250 | Encoding::Iso8859_2 | Encoding::Cp852 => "Central European",
            Encoding::Windows1251 | Encoding::Koi8R => "Cyrillic",
            Encoding::Cp437 => "DOS, English",
        }
    }

    /// For one-byte encodings: the characters of bytes 0x80–0xFF.
    fn high(self) -> Option<&'static [char; 128]> {
        match self {
            Encoding::Windows1252 => Some(&WINDOWS1252),
            Encoding::Windows1250 => Some(&WINDOWS1250),
            Encoding::Windows1251 => Some(&WINDOWS1251),
            Encoding::Iso8859_2 => Some(&ISO8859_2),
            Encoding::Cp852 => Some(&CP852),
            Encoding::Cp437 => Some(&CP437),
            Encoding::Koi8R => Some(&KOI8R),
            _ => None,
        }
    }

    /// The character byte `b` stands for, in a one-byte encoding.
    pub fn char_of(self, b: u8) -> Option<char> {
        let high = self.high()?;
        Some(if b < 0x80 { b as char } else { high[(b - 0x80) as usize] })
    }

    /// The byte that stands for `c`, in a one-byte encoding.
    pub fn byte_of(self, c: char) -> Option<u8> {
        if (c as u32) < 0x80 {
            return self.high().map(|_| c as u8);
        }
        let i = self.high()?.iter().position(|&h| h == c)?;
        Some(0x80 + i as u8)
    }

    /// Lines end with the byte 0x0A, as in ASCII (all but UTF-16).
    pub fn ascii_newlines(self) -> bool {
        self.unit() == 1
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

    /// Of the newlines in `data`: how many end a line with `CRLF`, and how
    /// many with `LF` alone. One whose `CR` would be before `data` (a block's
    /// first character) isn't counted.
    pub fn count_line_ends(self, data: &[u8]) -> (u32, u32) {
        let (mut crlf, mut lf) = (0, 0);
        for i in memchr_iter(b'\n', data) {
            if self.newline_at(data, i).is_none() {
                continue;
            }
            // Is the code unit before the newline's a CR?
            let cr = match self {
                Encoding::Utf16Le => i.checked_sub(2).map(|j| data[j] == b'\r' && data[j + 1] == 0),
                Encoding::Utf16Be => i.checked_sub(3).map(|j| data[j] == 0 && data[j + 1] == b'\r'),
                _ => i.checked_sub(1).map(|j| data[j] == b'\r'),
            };
            match cr {
                Some(true) => crlf += 1,
                Some(false) => lf += 1,
                None => {}
            }
        }
        (crlf, lf)
    }

    /// How many newlines `data` holds.
    pub fn count_newlines(self, data: &[u8]) -> u32 {
        if self.unit() == 1 {
            memchr_iter(b'\n', data).count() as u32
        } else {
            memchr_iter(b'\n', data).filter(|&i| self.newline_at(data, i).is_some()).count() as u32
        }
    }

    /// Decodes text (to copy it): invalid sequences become U+FFFD.
    pub fn decode(self, bytes: &[u8]) -> String {
        match self {
            Encoding::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
            Encoding::Windows1252
            | Encoding::Windows1250
            | Encoding::Windows1251
            | Encoding::Iso8859_2
            | Encoding::Cp852
            | Encoding::Cp437
            | Encoding::Koi8R => bytes.iter().map(|&b| self.char_of(b).unwrap_or('\u{FFFD}')).collect(),
            Encoding::Utf16Le | Encoding::Utf16Be => {
                let le = self == Encoding::Utf16Le;
                let units = bytes.as_chunks::<2>().0.iter().map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) });
                char::decode_utf16(units).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
            }
        }
    }

    /// Decodes a line (or part of one) for display: invalid sequences become
    /// U+FFFD; a line end (`\n`, `\r\n`) is dropped.
    pub fn decode_line(self, bytes: &[u8]) -> String {
        let mut s = self.decode(bytes);
        if s.ends_with('\n') {
            s.pop();
            if s.ends_with('\r') {
                s.pop();
            }
        }
        s
    }
}

impl Encoding {
    /// Calls `f(character, offset)` for each character of `bytes`, with the
    /// offset of its first byte. Invalid sequences are U+FFFD, a byte (or
    /// a UTF-16 unit) each.
    pub fn for_each_char(self, bytes: &[u8], mut f: impl FnMut(char, usize)) {
        match self {
            Encoding::Utf8 => {
                let mut at = 0;
                for chunk in bytes.utf8_chunks() {
                    for (i, c) in chunk.valid().char_indices() {
                        f(c, at + i);
                    }
                    at += chunk.valid().len();
                    for k in 0..chunk.invalid().len() {
                        f(char::REPLACEMENT_CHARACTER, at + k);
                    }
                    at += chunk.invalid().len();
                }
            }
            Encoding::Windows1252
            | Encoding::Windows1250
            | Encoding::Windows1251
            | Encoding::Iso8859_2
            | Encoding::Cp852
            | Encoding::Cp437
            | Encoding::Koi8R => {
                for (i, &b) in bytes.iter().enumerate() {
                    f(self.char_of(b).unwrap_or('\u{FFFD}'), i);
                }
            }
            Encoding::Utf16Le | Encoding::Utf16Be => {
                let le = self == Encoding::Utf16Le;
                let units = bytes.as_chunks::<2>().0.iter().map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) });
                let mut at = 0;
                for r in char::decode_utf16(units) {
                    let (c, n) = match r {
                        Ok(c) => (c, c.len_utf16() * 2),
                        Err(_) => (char::REPLACEMENT_CHARACTER, 2),
                    };
                    f(c, at);
                    at += n;
                }
            }
        }
    }
}

/// The character a Windows-1252 byte stands for.
pub fn windows_1252(b: u8) -> char {
    Encoding::Windows1252.char_of(b).unwrap_or('\u{FFFD}')
}

// The tables, from Python's codecs. Bytes a code page leaves undefined
// stand for the control characters of the same number (as Windows has it).

/// cp1250: the characters of bytes 0x80–0xFF.
const WINDOWS1250: [char; 128] = [
    '€', '\u{81}', '‚', '\u{83}', '„', '…', '†', '‡',
    '\u{88}', '‰', 'Š', '‹', 'Ś', 'Ť', 'Ž', 'Ź',
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—',
    '\u{98}', '™', 'š', '›', 'ś', 'ť', 'ž', 'ź',
    '\u{A0}', 'ˇ', '˘', 'Ł', '¤', 'Ą', '¦', '§',
    '¨', '©', 'Ş', '«', '¬', '\u{AD}', '®', 'Ż',
    '°', '±', '˛', 'ł', '´', 'µ', '¶', '·',
    '¸', 'ą', 'ş', '»', 'Ľ', '˝', 'ľ', 'ż',
    'Ŕ', 'Á', 'Â', 'Ă', 'Ä', 'Ĺ', 'Ć', 'Ç',
    'Č', 'É', 'Ę', 'Ë', 'Ě', 'Í', 'Î', 'Ď',
    'Đ', 'Ń', 'Ň', 'Ó', 'Ô', 'Ő', 'Ö', '×',
    'Ř', 'Ů', 'Ú', 'Ű', 'Ü', 'Ý', 'Ţ', 'ß',
    'ŕ', 'á', 'â', 'ă', 'ä', 'ĺ', 'ć', 'ç',
    'č', 'é', 'ę', 'ë', 'ě', 'í', 'î', 'ď',
    'đ', 'ń', 'ň', 'ó', 'ô', 'ő', 'ö', '÷',
    'ř', 'ů', 'ú', 'ű', 'ü', 'ý', 'ţ', '˙',
];

/// cp1251: the characters of bytes 0x80–0xFF.
const WINDOWS1251: [char; 128] = [
    'Ђ', 'Ѓ', '‚', 'ѓ', '„', '…', '†', '‡',
    '€', '‰', 'Љ', '‹', 'Њ', 'Ќ', 'Ћ', 'Џ',
    'ђ', '‘', '’', '“', '”', '•', '–', '—',
    '\u{98}', '™', 'љ', '›', 'њ', 'ќ', 'ћ', 'џ',
    '\u{A0}', 'Ў', 'ў', 'Ј', '¤', 'Ґ', '¦', '§',
    'Ё', '©', 'Є', '«', '¬', '\u{AD}', '®', 'Ї',
    '°', '±', 'І', 'і', 'ґ', 'µ', '¶', '·',
    'ё', '№', 'є', '»', 'ј', 'Ѕ', 'ѕ', 'ї',
    'А', 'Б', 'В', 'Г', 'Д', 'Е', 'Ж', 'З',
    'И', 'Й', 'К', 'Л', 'М', 'Н', 'О', 'П',
    'Р', 'С', 'Т', 'У', 'Ф', 'Х', 'Ц', 'Ч',
    'Ш', 'Щ', 'Ъ', 'Ы', 'Ь', 'Э', 'Ю', 'Я',
    'а', 'б', 'в', 'г', 'д', 'е', 'ж', 'з',
    'и', 'й', 'к', 'л', 'м', 'н', 'о', 'п',
    'р', 'с', 'т', 'у', 'ф', 'х', 'ц', 'ч',
    'ш', 'щ', 'ъ', 'ы', 'ь', 'э', 'ю', 'я',
];

/// cp1252: the characters of bytes 0x80–0xFF.
const WINDOWS1252: [char; 128] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡',
    'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž', '\u{8F}',
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—',
    '˜', '™', 'š', '›', 'œ', '\u{9D}', 'ž', 'Ÿ',
    '\u{A0}', '¡', '¢', '£', '¤', '¥', '¦', '§',
    '¨', '©', 'ª', '«', '¬', '\u{AD}', '®', '¯',
    '°', '±', '²', '³', '´', 'µ', '¶', '·',
    '¸', '¹', 'º', '»', '¼', '½', '¾', '¿',
    'À', 'Á', 'Â', 'Ã', 'Ä', 'Å', 'Æ', 'Ç',
    'È', 'É', 'Ê', 'Ë', 'Ì', 'Í', 'Î', 'Ï',
    'Ð', 'Ñ', 'Ò', 'Ó', 'Ô', 'Õ', 'Ö', '×',
    'Ø', 'Ù', 'Ú', 'Û', 'Ü', 'Ý', 'Þ', 'ß',
    'à', 'á', 'â', 'ã', 'ä', 'å', 'æ', 'ç',
    'è', 'é', 'ê', 'ë', 'ì', 'í', 'î', 'ï',
    'ð', 'ñ', 'ò', 'ó', 'ô', 'õ', 'ö', '÷',
    'ø', 'ù', 'ú', 'û', 'ü', 'ý', 'þ', 'ÿ',
];

/// iso8859_2: the characters of bytes 0x80–0xFF.
const ISO8859_2: [char; 128] = [
    '\u{80}', '\u{81}', '\u{82}', '\u{83}', '\u{84}', '\u{85}', '\u{86}', '\u{87}',
    '\u{88}', '\u{89}', '\u{8A}', '\u{8B}', '\u{8C}', '\u{8D}', '\u{8E}', '\u{8F}',
    '\u{90}', '\u{91}', '\u{92}', '\u{93}', '\u{94}', '\u{95}', '\u{96}', '\u{97}',
    '\u{98}', '\u{99}', '\u{9A}', '\u{9B}', '\u{9C}', '\u{9D}', '\u{9E}', '\u{9F}',
    '\u{A0}', 'Ą', '˘', 'Ł', '¤', 'Ľ', 'Ś', '§',
    '¨', 'Š', 'Ş', 'Ť', 'Ź', '\u{AD}', 'Ž', 'Ż',
    '°', 'ą', '˛', 'ł', '´', 'ľ', 'ś', 'ˇ',
    '¸', 'š', 'ş', 'ť', 'ź', '˝', 'ž', 'ż',
    'Ŕ', 'Á', 'Â', 'Ă', 'Ä', 'Ĺ', 'Ć', 'Ç',
    'Č', 'É', 'Ę', 'Ë', 'Ě', 'Í', 'Î', 'Ď',
    'Đ', 'Ń', 'Ň', 'Ó', 'Ô', 'Ő', 'Ö', '×',
    'Ř', 'Ů', 'Ú', 'Ű', 'Ü', 'Ý', 'Ţ', 'ß',
    'ŕ', 'á', 'â', 'ă', 'ä', 'ĺ', 'ć', 'ç',
    'č', 'é', 'ę', 'ë', 'ě', 'í', 'î', 'ď',
    'đ', 'ń', 'ň', 'ó', 'ô', 'ő', 'ö', '÷',
    'ř', 'ů', 'ú', 'ű', 'ü', 'ý', 'ţ', '˙',
];

/// cp852: the characters of bytes 0x80–0xFF.
const CP852: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'ů', 'ć', 'ç',
    'ł', 'ë', 'Ő', 'ő', 'î', 'Ź', 'Ä', 'Ć',
    'É', 'Ĺ', 'ĺ', 'ô', 'ö', 'Ľ', 'ľ', 'Ś',
    'ś', 'Ö', 'Ü', 'Ť', 'ť', 'Ł', '×', 'č',
    'á', 'í', 'ó', 'ú', 'Ą', 'ą', 'Ž', 'ž',
    'Ę', 'ę', '¬', 'ź', 'Č', 'ş', '«', '»',
    '░', '▒', '▓', '│', '┤', 'Á', 'Â', 'Ě',
    'Ş', '╣', '║', '╗', '╝', 'Ż', 'ż', '┐',
    '└', '┴', '┬', '├', '─', '┼', 'Ă', 'ă',
    '╚', '╔', '╩', '╦', '╠', '═', '╬', '¤',
    'đ', 'Đ', 'Ď', 'Ë', 'ď', 'Ň', 'Í', 'Î',
    'ě', '┘', '┌', '█', '▄', 'Ţ', 'Ů', '▀',
    'Ó', 'ß', 'Ô', 'Ń', 'ń', 'ň', 'Š', 'š',
    'Ŕ', 'Ú', 'ŕ', 'Ű', 'ý', 'Ý', 'ţ', '´',
    '\u{AD}', '˝', '˛', 'ˇ', '˘', '§', '÷', '¸',
    '°', '¨', '˙', 'ű', 'Ř', 'ř', '■', '\u{A0}',
];

/// cp437: the characters of bytes 0x80–0xFF.
const CP437: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç',
    'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å',
    'É', 'æ', 'Æ', 'ô', 'ö', 'ò', 'û', 'ù',
    'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ',
    'á', 'í', 'ó', 'ú', 'ñ', 'Ñ', 'ª', 'º',
    '¿', '⌐', '¬', '½', '¼', '¡', '«', '»',
    '░', '▒', '▓', '│', '┤', '╡', '╢', '╖',
    '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐',
    '└', '┴', '┬', '├', '─', '┼', '╞', '╟',
    '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧',
    '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫',
    '╪', '┘', '┌', '█', '▄', '▌', '▐', '▀',
    'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ',
    'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩',
    '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈',
    '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{A0}',
];

/// koi8_r: the characters of bytes 0x80–0xFF.
const KOI8R: [char; 128] = [
    '─', '│', '┌', '┐', '└', '┘', '├', '┤',
    '┬', '┴', '┼', '▀', '▄', '█', '▌', '▐',
    '░', '▒', '▓', '⌠', '■', '∙', '√', '≈',
    '≤', '≥', '\u{A0}', '⌡', '°', '²', '·', '÷',
    '═', '║', '╒', 'ё', '╓', '╔', '╕', '╖',
    '╗', '╘', '╙', '╚', '╛', '╜', '╝', '╞',
    '╟', '╠', '╡', 'Ё', '╢', '╣', '╤', '╥',
    '╦', '╧', '╨', '╩', '╪', '╫', '╬', '©',
    'ю', 'а', 'б', 'ц', 'д', 'е', 'ф', 'г',
    'х', 'и', 'й', 'к', 'л', 'м', 'н', 'о',
    'п', 'я', 'р', 'с', 'т', 'у', 'ж', 'в',
    'ь', 'ы', 'з', 'ш', 'э', 'щ', 'ч', 'ъ',
    'Ю', 'А', 'Б', 'Ц', 'Д', 'Е', 'Ф', 'Г',
    'Х', 'И', 'Й', 'К', 'Л', 'М', 'Н', 'О',
    'П', 'Я', 'Р', 'С', 'Т', 'У', 'Ж', 'В',
    'Ь', 'Ы', 'З', 'Ш', 'Э', 'Щ', 'Ч', 'Ъ',
];

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str, le: bool) -> Vec<u8> {
        s.encode_utf16().flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() }).collect()
    }

    #[test]
    fn line_ends_are_counted_in_each_encoding() {
        let text = "a\r\nb\nc\r\n\n";
        assert_eq!(Encoding::Utf8.count_line_ends(text.as_bytes()), (2, 2));
        assert_eq!(Encoding::Utf16Le.count_line_ends(&utf16(text, true)), (2, 2));
        assert_eq!(Encoding::Utf16Be.count_line_ends(&utf16(text, false)), (2, 2));
        // A newline first in the data: its CR (if any) is in the block before.
        assert_eq!(Encoding::Utf8.count_line_ends(b"\nx\r\n"), (1, 0));
        assert_eq!(Encoding::Utf16Le.count_line_ends(&utf16("\nx\n", true)), (0, 1));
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
    fn characters_with_their_offsets() {
        let mut got = Vec::new();
        Encoding::Utf8.for_each_char("aé\u{1F600}".as_bytes(), |c, i| got.push((c, i)));
        assert_eq!(got, [('a', 0), ('é', 1), ('\u{1F600}', 3)]);
        got.clear();
        Encoding::Utf8.for_each_char(b"a\xffb", |c, i| got.push((c, i)));
        assert_eq!(got, [('a', 0), ('\u{FFFD}', 1), ('b', 2)]);
        got.clear();
        let le: Vec<u8> = "x\u{1F600}y".encode_utf16().flat_map(u16::to_le_bytes).collect();
        Encoding::Utf16Le.for_each_char(&le, |c, i| got.push((c, i)));
        assert_eq!(got, [('x', 0), ('\u{1F600}', 2), ('y', 6)]);
    }

    #[test]
    fn code_pages() {
        // "Žluťoučký kůň" in each Central European code page.
        let text = "Žluťoučký kůň";
        for e in [Encoding::Windows1250, Encoding::Iso8859_2, Encoding::Cp852] {
            let bytes: Vec<u8> = text.chars().map(|c| e.byte_of(c).unwrap()).collect();
            assert_eq!(bytes.len(), text.chars().count(), "one byte a character");
            assert_eq!(e.decode(&bytes), text, "{e:?}");
        }
        assert_eq!(Encoding::Windows1250.decode(b"\x8e"), "Ž");
        assert_eq!(Encoding::Iso8859_2.decode(b"\xae"), "Ž");
        assert_eq!(Encoding::Cp852.decode(b"\xa6"), "Ž");
        assert_eq!(Encoding::Windows1251.decode(b"\xcf\xf0\xe8\xe2\xe5\xf2"), "Привет");
        assert_eq!(Encoding::Koi8R.decode(b"\xf0\xd2\xc9\xd7\xc5\xd4"), "Привет");
        assert_eq!(Encoding::Cp437.decode(b"\xc9\xcd\xbb"), "╔═╗");
        assert_eq!(Encoding::Windows1252.decode(b"\x80\x81"), "€\u{81}", "undefined: the control character");
        assert_eq!(Encoding::Windows1250.byte_of('€'), Some(0x80));
        assert_eq!(Encoding::Windows1250.byte_of('日'), None);
        assert_eq!(Encoding::Utf8.byte_of('a'), None, "not a one-byte encoding");
        assert!(ALL.iter().all(|e| e.count_newlines(b"a\nb\n") == if e.unit() == 1 { 2 } else { 0 }));
    }

    #[test]
    fn decodes_lines() {
        assert_eq!(Encoding::Utf8.decode_line(b"caf\xc3\xa9\r\n"), "café");
        assert_eq!(Encoding::Utf8.decode_line(b"bad \xff"), "bad \u{FFFD}");
        assert_eq!(Encoding::Windows1252.decode_line(b"\x80 caf\xe9\n"), "€ café");
    }
}
