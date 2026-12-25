//! Human-friendly formatting of sizes, dates and counts.

pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if v < 10.0 {
        format!("{v:.1} {}", UNITS[unit])
    } else {
        format!("{v:.0} {}", UNITS[unit])
    }
}

pub fn time(mtime: Option<i64>) -> String {
    let Some(secs) = mtime else {
        return String::new();
    };
    local(secs).map_or_else(String::new, |t| t.strftime("%Y-%m-%d %H:%M").to_string())
}

/// `secs` (Unix time) as local date and time; None if out of range.
pub(crate) fn local(secs: i64) -> Option<jiff::civil::DateTime> {
    Some(jiff::tz::TimeZone::system().to_datetime(jiff::Timestamp::from_second(secs).ok()?))
}

pub fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}
