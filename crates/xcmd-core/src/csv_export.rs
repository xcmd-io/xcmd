//! Writing rows as CSV, as spreadsheets read it: the grid's Export to CSV
//! and the SQL consoles' `:out`.
//!
//! The defaults follow this computer's settings as Excel does: where the
//! decimal separator is a comma (Slovak, German…), fields are separated by
//! `;` and numbers written with a decimal comma.

use std::io::{self, Write};

/// How the file is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    pub delimiter: char,
    /// UTF-8 with a byte order mark (Excel needs it to read UTF-8).
    pub bom: bool,
    /// The columns' names first.
    pub header: bool,
    /// Numbers with a decimal comma (`1,5`), as spreadsheets here read them.
    pub decimal_comma: bool,
}

impl Default for Options {
    /// This computer's: see [`list_separator`] and [`decimal_separator`].
    fn default() -> Self {
        let decimal_comma = decimal_separator() == ',';
        Options { delimiter: list_separator(), bom: true, header: true, decimal_comma }
    }
}

/// The delimiters offered, and their names.
pub const DELIMITERS: [(char, &str); 3] = [(',', "Comma"), (';', "Semicolon"), ('\t', "Tab")];

/// Writes rows to `out`.
pub struct Writer<W: Write> {
    out: W,
    options: Options,
    pub rows: u64,
}

impl<W: Write> Writer<W> {
    /// Starts the file (its BOM, if asked).
    pub fn new(mut out: W, options: Options) -> io::Result<Self> {
        if options.bom {
            out.write_all("\u{feff}".as_bytes())?;
        }
        Ok(Writer { out, options, rows: 0 })
    }

    /// The header row (written only if the options ask for it).
    pub fn header<S: AsRef<str>>(&mut self, names: &[S]) -> io::Result<()> {
        if !self.options.header {
            return Ok(());
        }
        let line = line(names.iter().map(|n| Field::Text(n.as_ref())), &self.options);
        self.out.write_all(line.as_bytes())
    }

    pub fn row<'a>(&mut self, fields: impl IntoIterator<Item = Field<'a>>) -> io::Result<()> {
        let line = line(fields, &self.options);
        self.rows += 1;
        self.out.write_all(line.as_bytes())
    }

    pub fn finish(mut self) -> io::Result<W> {
        self.out.flush()?;
        Ok(self.out)
    }
}

/// A value to write.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Field<'a> {
    /// NULL: an empty field.
    Null,
    Text(&'a str),
    /// A number as text (`12.50`, `-3`, `1e10`): its decimal point becomes
    /// a comma with [`Options::decimal_comma`].
    Number(&'a str),
}

/// One CSV line (ended by CRLF, as RFC 4180 and Excel have it).
pub fn line<'a>(fields: impl IntoIterator<Item = Field<'a>>, options: &Options) -> String {
    let mut out = String::new();
    for (i, field) in fields.into_iter().enumerate() {
        if i > 0 {
            out.push(options.delimiter);
        }
        match field {
            Field::Null => {}
            Field::Number(n) if options.decimal_comma && is_number(n) => quoted(&mut out, &n.replacen('.', ",", 1), options.delimiter),
            Field::Number(text) | Field::Text(text) => quoted(&mut out, text, options.delimiter),
        }
    }
    out.push_str("\r\n");
    out
}

/// Whether `text` is a plain number (digits, a sign, one point, an
/// exponent): only those get a decimal comma.
fn is_number(text: &str) -> bool {
    let t = text.trim_start_matches(['-', '+']);
    !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '-' | '+')) && t.matches('.').count() <= 1
}

/// `text` as a field: in quotes (doubled inside) if it holds the delimiter,
/// a quote or a line break, or begins or ends with a space.
fn quoted(out: &mut String, text: &str, delimiter: char) {
    let needs = text.contains([delimiter, '"', '\n', '\r']) || text.starts_with(' ') || text.ends_with(' ');
    if needs {
        out.push('"');
        out.push_str(&text.replace('"', "\"\""));
        out.push('"');
    } else {
        out.push_str(text);
    }
}

/// This computer's decimal separator (`.` or `,`).
pub fn decimal_separator() -> char {
    #[cfg(windows)]
    if let Some(c) = windows::locale_char(windows::LOCALE_SDECIMAL) {
        return c;
    }
    match language().as_deref() {
        Some(language) if comma_language(language) => ',',
        _ => '.',
    }
}

/// The separator of lists this computer's spreadsheets expect in CSV:
/// Windows' list separator; elsewhere `;` where the decimal separator is
/// a comma, else `,`.
pub fn list_separator() -> char {
    #[cfg(windows)]
    if let Some(c) = windows::locale_char(windows::LOCALE_SLIST).filter(|c| matches!(c, ',' | ';' | '\t')) {
        return c;
    }
    if decimal_separator() == ',' { ';' } else { ',' }
}

/// The language and region of numbers (`sk_SK`), from the environment.
fn language() -> Option<String> {
    ["LC_ALL", "LC_NUMERIC", "LANG"].iter().filter_map(|v| std::env::var(v).ok()).find(|v| !v.is_empty() && v != "C" && v != "POSIX")
}

/// Whether a locale (`de_DE.UTF-8`) writes numbers with a decimal comma.
fn comma_language(locale: &str) -> bool {
    let name = locale.split(['.', '@']).next().unwrap_or_default();
    let (language, region) = name.split_once(['_', '-']).unwrap_or((name, ""));
    // Switzerland and Liechtenstein write a point in German and Italian.
    if matches!(region, "CH" | "LI") && matches!(language, "de" | "it") {
        return false;
    }
    matches!(
        language,
        "af" | "az" | "be" | "bg" | "bs" | "ca" | "cs" | "da" | "de" | "el" | "es" | "et" | "eu" | "fi" | "fo" | "fr" | "gl" | "hr" | "hu"
            | "hy" | "id" | "is" | "it" | "ka" | "kk" | "ky" | "lt" | "lv" | "mk" | "mn" | "nb" | "nl" | "nn" | "no" | "pl" | "pt" | "ro" | "ru"
            | "sk" | "sl" | "sq" | "sr" | "sv" | "tr" | "uk" | "uz" | "vi"
    ) && !(language == "es" && matches!(region, "MX" | "US" | "PR" | "GT" | "HN" | "NI" | "PA" | "SV" | "DO"))
}

#[cfg(windows)]
mod windows {
    pub const LOCALE_SDECIMAL: u32 = 0x0E;
    pub const LOCALE_SLIST: u32 = 0x0C;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocaleInfoEx(name: *const u16, lctype: u32, data: *mut u16, len: i32) -> i32;
    }

    /// The user's locale setting `what`, if it is one character.
    pub fn locale_char(what: u32) -> Option<char> {
        let mut buffer = [0u16; 8];
        // SAFETY: a null name is the user's default locale; the buffer's
        // length is passed with it.
        let n = unsafe { GetLocaleInfoEx(std::ptr::null(), what, buffer.as_mut_ptr(), buffer.len() as i32) };
        let text = String::from_utf16_lossy(&buffer[..usize::try_from(n).ok()?.saturating_sub(1)]);
        let mut chars = text.chars();
        let c = chars.next()?;
        chars.next().is_none().then_some(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(delimiter: char, decimal_comma: bool) -> Options {
        Options { delimiter, bom: false, header: true, decimal_comma }
    }

    #[test]
    fn fields_are_quoted_only_when_they_need_it() {
        let o = options(',', false);
        assert_eq!(line([Field::Text("a"), Field::Null, Field::Number("1.5")], &o), "a,,1.5\r\n");
        assert_eq!(line([Field::Text("a,b"), Field::Text("say \"hi\""), Field::Text("two\nlines"), Field::Text(" pad")], &o), "\"a,b\",\"say \"\"hi\"\"\",\"two\nlines\",\" pad\"\r\n");
        // With ; the comma needs no quotes, and numbers get a decimal comma.
        let o = options(';', true);
        assert_eq!(line([Field::Text("a,b"), Field::Number("-12.50"), Field::Number("3"), Field::Number("1.2.3"), Field::Text("1.5")], &o), "a,b;-12,50;3;1.2.3;1.5\r\n");
    }

    #[test]
    fn the_writer_puts_a_bom_and_the_header_first() {
        let mut w = Writer::new(Vec::new(), Options { delimiter: '\t', bom: true, header: true, decimal_comma: false }).unwrap();
        w.header(&["id", "name"]).unwrap();
        w.row([Field::Number("1"), Field::Text("Ann")]).unwrap();
        assert_eq!(w.rows, 1);
        assert_eq!(String::from_utf8(w.finish().unwrap()).unwrap(), "\u{feff}id\tname\r\n1\tAnn\r\n");
        let mut w = Writer::new(Vec::new(), Options { delimiter: ',', bom: false, header: false, decimal_comma: false }).unwrap();
        w.header(&["id"]).unwrap();
        assert!(w.finish().unwrap().is_empty());
    }

    #[test]
    fn languages_with_a_decimal_comma() {
        for comma in ["sk_SK.UTF-8", "de_DE", "fr-FR", "pt_BR", "ru_RU.UTF-8@x", "es_ES"] {
            assert!(comma_language(comma), "{comma}");
        }
        for point in ["en_US.UTF-8", "de_CH", "ja_JP", "es_MX", "zh_CN", "C"] {
            assert!(!comma_language(point), "{point}");
        }
    }
}
