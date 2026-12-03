//! Dates in names: `YYYY-MM-DD` style formats, in local time.

use chrono::{Datelike, Timelike};

/// The default format of a date in a name (no `:`, which Windows forbids).
pub const DEFAULT: &str = "YYYY-MM-DD";

/// Year, month, day, hour, minute, second of `secs` (Unix time) in local time.
pub fn parts(secs: i64) -> Option<[i64; 6]> {
    let t = chrono::DateTime::from_timestamp(secs, 0)?.with_timezone(&chrono::Local);
    Some([t.year() as i64, t.month() as i64, t.day() as i64, t.hour() as i64, t.minute() as i64, t.second() as i64])
}

/// `secs` in format `fmt`: `YYYY`, `YY`, `MM`, `DD`, `hh`, `mm`, `ss` are
/// replaced, everything else is kept.
pub fn format(secs: i64, fmt: &str) -> String {
    let Some(p) = parts(secs) else { return String::new() };
    format_parts(p, fmt)
}

pub fn format_parts(p: [i64; 6], fmt: &str) -> String {
    const TOKENS: [(&str, usize, usize); 7] =
        [("YYYY", 0, 4), ("YY", 0, 2), ("MM", 1, 2), ("DD", 2, 2), ("hh", 3, 2), ("mm", 4, 2), ("ss", 5, 2)];
    let mut out = String::new();
    let mut rest = fmt;
    'outer: while !rest.is_empty() {
        for (tok, part, width) in TOKENS {
            if let Some(r) = rest.strip_prefix(tok) {
                let v = if tok == "YY" { p[part].rem_euclid(100) } else { p[part] };
                out.push_str(&format!("{v:0width$}"));
                rest = r;
                continue 'outer;
            }
        }
        let c = rest.chars().next().unwrap_or_default();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        let p = [2026, 3, 7, 9, 5, 0];
        assert_eq!(format_parts(p, DEFAULT), "2026-03-07");
        assert_eq!(format_parts(p, "YYMMDD_hhmmss"), "260307_090500");
        assert_eq!(format_parts(p, "D.M. YYYY"), "D.M. 2026");
    }
}
