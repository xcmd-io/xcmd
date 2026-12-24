//! Incremental CSV records in the viewer's text encodings.

use std::io::{self, BufReader, Read, Seek, SeekFrom};

use super::encoding::Encoding;

const MAX_RECORD: usize = 16 * 1024 * 1024;
const MAX_FIELDS: usize = 16_384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Separator {
    Comma,
    Semicolon,
    Tab,
}

impl Separator {
    pub const ALL: [Self; 3] = [Self::Comma, Self::Semicolon, Self::Tab];

    pub fn label(self) -> &'static str {
        match self {
            Self::Comma => "Comma",
            Self::Semicolon => "Semicolon",
            Self::Tab => "Tab",
        }
    }

    fn byte(self) -> u8 {
        match self {
            Self::Comma => b',',
            Self::Semicolon => b';',
            Self::Tab => b'\t',
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    Plain,
    Quoted,
    AfterQuote,
}

pub struct Reader<R> {
    input: BufReader<R>,
    encoding: Encoding,
    separator: Separator,
}

impl<R: Read + Seek> Reader<R> {
    pub fn new(input: R, encoding: Encoding, separator: Separator) -> Self {
        Self { input: BufReader::with_capacity(64 * 1024, input), encoding, separator }
    }

    pub fn position(&mut self) -> io::Result<u64> {
        self.input.stream_position()
    }

    pub fn seek(&mut self, offset: u64) -> io::Result<()> {
        let current = self.position()?;
        if let Ok(relative) = i64::try_from(i128::from(offset) - i128::from(current)) {
            self.input.seek_relative(relative)?;
        } else {
            self.input.seek(SeekFrom::Start(offset))?;
        }
        Ok(())
    }

    fn unit(&mut self) -> io::Result<Option<(u16, [u8; 2])>> {
        let mut bytes = [0; 2];
        if self.input.read(&mut bytes[..1])? == 0 {
            return Ok(None);
        }
        let value = match self.encoding {
            Encoding::Utf16Le | Encoding::Utf16Be => {
                self.input.read_exact(&mut bytes[1..])?;
                if self.encoding == Encoding::Utf16Le {
                    u16::from_le_bytes(bytes)
                } else {
                    u16::from_be_bytes(bytes)
                }
            }
            _ => u16::from(bytes[0]),
        };
        Ok(Some((value, bytes)))
    }

    fn push(&self, field: &mut Vec<u8>, bytes: [u8; 2]) {
        field.extend_from_slice(&bytes[..self.encoding.unit()]);
    }

    fn finish_field(&self, fields: &mut Vec<String>, field: &mut Vec<u8>) -> io::Result<()> {
        if fields.len() >= MAX_FIELDS {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "CSV record has too many fields"));
        }
        fields.push(self.encoding.decode(field));
        field.clear();
        Ok(())
    }

    pub fn record(&mut self) -> io::Result<Option<Vec<String>>> {
        let mut fields = Vec::new();
        let mut field = Vec::new();
        let mut state = State::Start;
        let mut bytes_read = 0usize;
        let mut started = false;
        loop {
            let Some((value, bytes)) = self.unit()? else {
                if !started {
                    return Ok(None);
                }
                if state == State::Quoted {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "Unterminated quoted CSV field"));
                }
                self.finish_field(&mut fields, &mut field)?;
                return Ok(Some(fields));
            };
            started = true;
            bytes_read += self.encoding.unit();
            if bytes_read > MAX_RECORD {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "CSV record exceeds 16 MiB"));
            }
            if state == State::Quoted {
                if value == u16::from(b'"') {
                    state = State::AfterQuote;
                } else {
                    self.push(&mut field, bytes);
                }
                continue;
            }
            if state == State::AfterQuote && value == u16::from(b'"') {
                self.push(&mut field, bytes);
                state = State::Quoted;
                continue;
            }
            if value == u16::from(self.separator.byte()) {
                self.finish_field(&mut fields, &mut field)?;
                state = State::Start;
            } else if value == u16::from(b'\r') || value == u16::from(b'\n') {
                if value == u16::from(b'\r') {
                    let position = self.position()?;
                    if self.unit()?.is_some_and(|(next, _)| next != u16::from(b'\n')) {
                        self.seek(position)?;
                    }
                }
                self.finish_field(&mut fields, &mut field)?;
                return Ok(Some(fields));
            } else if state == State::Start && value == u16::from(b'"') {
                state = State::Quoted;
            } else if state == State::AfterQuote || value == u16::from(b'"') {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "Unexpected quote in CSV record"));
            } else {
                self.push(&mut field, bytes);
                state = State::Plain;
            }
        }
    }
}

/// Detect a separator from complete records in a bounded prefix. Ties use comma.
pub fn detect(prefix: &[u8], encoding: Encoding, bom: usize) -> Separator {
    let prefix = prefix.get(bom.min(prefix.len())..).unwrap_or_default();
    let mut best = (0usize, 0usize);
    let mut chosen = Separator::Comma;
    for separator in Separator::ALL {
        let mut reader = Reader::new(io::Cursor::new(prefix), encoding, separator);
        let mut counts = std::collections::BTreeMap::<usize, usize>::new();
        for _ in 0..32 {
            match reader.record() {
                Ok(Some(row)) if row.len() > 1 => *counts.entry(row.len()).or_default() += 1,
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        let score = counts.into_iter().map(|(fields, rows)| (rows, fields)).max().unwrap_or_default();
        if score > best {
            best = score;
            chosen = separator;
        }
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_records_and_mixed_line_endings() {
        let data = b"name,description\r\n\"A, B\",\"two\r\nlines\"\r\"C\"\"D\",last\n";
        let mut reader = Reader::new(io::Cursor::new(data), Encoding::Utf8, Separator::Comma);
        assert_eq!(reader.record().unwrap().unwrap(), ["name", "description"]);
        let offset = reader.position().unwrap();
        assert_eq!(reader.record().unwrap().unwrap(), ["A, B", "two\r\nlines"]);
        assert_eq!(reader.record().unwrap().unwrap(), ["C\"D", "last"]);
        assert!(reader.record().unwrap().is_none());
        reader.seek(offset).unwrap();
        assert_eq!(reader.record().unwrap().unwrap(), ["A, B", "two\r\nlines"]);
    }

    #[test]
    fn detects_separators_without_counting_quoted_content() {
        assert_eq!(detect(b"one;two\n\"a,b,c\";value\n", Encoding::Utf8, 0), Separator::Semicolon);
        assert_eq!(detect(b"one\ttwo\n1\t2\n", Encoding::Utf8, 0), Separator::Tab);
        assert_eq!(detect(b"single\n", Encoding::Utf8, 0), Separator::Comma);
    }

    #[test]
    fn utf16_and_legacy_encodings() {
        let text = "Name;Value\r\nŽluťoučký;\"hello\nworld\"";
        for (enc, le) in [(Encoding::Utf16Le, true), (Encoding::Utf16Be, false)] {
            let bytes: Vec<u8> = text.encode_utf16().flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() }).collect();
            assert_eq!(detect(&bytes, enc, 0), Separator::Semicolon);
            let mut reader = Reader::new(io::Cursor::new(bytes), enc, Separator::Semicolon);
            assert_eq!(reader.record().unwrap().unwrap(), ["Name", "Value"]);
            assert_eq!(reader.record().unwrap().unwrap(), ["Žluťoučký", "hello\nworld"]);
        }
        let mut reader = Reader::new(io::Cursor::new(b"caf\xe9,ok"), Encoding::Windows1252, Separator::Comma);
        assert_eq!(reader.record().unwrap().unwrap(), ["café", "ok"]);
    }

    #[test]
    fn reports_malformed_records() {
        for bytes in [&b"\"unfinished"[..], &b"a\"b,c"[..], &b"\"a\"x,b"[..]] {
            let mut reader = Reader::new(io::Cursor::new(bytes), Encoding::Utf8, Separator::Comma);
            assert_eq!(reader.record().unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn reads_records_across_buffer_boundaries() {
        let value = "é".repeat(32767);
        let bytes = format!("\"{value}\",end\r\nnext,row").into_bytes();
        let mut reader = Reader::new(io::Cursor::new(bytes), Encoding::Utf8, Separator::Comma);
        assert_eq!(reader.record().unwrap().unwrap(), [value, "end".into()]);
        assert_eq!(reader.record().unwrap().unwrap(), ["next", "row"]);
    }

    #[test]
    fn rejects_record_and_field_limits() {
        let oversized = vec![b'x'; MAX_RECORD + 1];
        let mut reader = Reader::new(io::Cursor::new(oversized), Encoding::Utf8, Separator::Comma);
        assert_eq!(reader.record().unwrap_err().kind(), io::ErrorKind::InvalidData);

        let fields = vec![b','; MAX_FIELDS];
        let mut reader = Reader::new(io::Cursor::new(fields), Encoding::Utf8, Separator::Comma);
        assert_eq!(reader.record().unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
