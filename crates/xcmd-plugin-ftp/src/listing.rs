//! Folder listings: MLSD's facts (RFC 3659), and `LIST` as Unix and
//! Windows (IIS) servers write it.

use xcmd_plugin_kit::server::RemoteEntry;

/// Days from 1970-01-01 (proleptic Gregorian).
fn days(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn time(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64) -> Option<i64> {
    ((1..=12).contains(&month) && (1..=31).contains(&day) && hour < 24 && minute < 60 && second <= 60)
        .then(|| days(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// `YYYYMMDDHHMMSS[.sss]` (MLSD, MDTM; UTC) as Unix seconds.
pub fn timeval(text: &str) -> Option<i64> {
    let digits = text.split('.').next()?;
    if digits.len() != 14 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = |at: usize, len: usize| digits[at..at + len].parse::<i64>().ok();
    time(n(0, 4)?, n(4, 2)?, n(6, 2)?, n(8, 2)?, n(10, 2)?, n(12, 2)?)
}

/// Unix seconds as `YYYYMMDDHHMMSS` (MFMT).
pub fn format_timeval(unix: i64) -> String {
    let (day, second) = (unix.div_euclid(86_400), unix.rem_euclid(86_400));
    // Civil from days (Howard Hinnant's algorithm).
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}{:02}{:02}{:02}", second / 3600, second / 60 % 60, second % 60)
}

/// One MLSD/MLST line (`type=file;size=12;modify=…; name`): the entry,
/// or None for `.`, `..` and lines that aren't one.
pub fn mlsd_line(line: &str) -> Option<RemoteEntry> {
    let (facts, name) = line.split_once(' ')?;
    let mut entry = RemoteEntry { name: name.to_owned(), ..Default::default() };
    for fact in facts.split(';').filter(|f| !f.is_empty()) {
        let (key, value) = fact.split_once('=')?;
        match key.to_ascii_lowercase().as_str() {
            "type" => match value.to_ascii_lowercase().as_str() {
                "file" => {}
                "dir" => entry.directory = true,
                "cdir" | "pdir" => return None,
                other if other.starts_with("os.unix=slink") || other.starts_with("os.unix=symlink") => entry.link = true,
                _ => {}
            },
            "size" | "sizd" if !entry.directory => entry.size = value.parse().ok(),
            "modify" => entry.mtime = timeval(value),
            _ => {}
        }
    }
    if entry.directory {
        entry.size = None;
    }
    (!entry.name.is_empty() && entry.name != "." && entry.name != "..").then_some(entry)
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];

/// The words of `line` and where each starts.
fn words(line: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in line.char_indices() {
        match (c.is_whitespace(), start) {
            (true, Some(s)) => {
                out.push((s, &line[s..i]));
                start = None;
            }
            (false, None) => start = Some(i),
            _ => {}
        }
    }
    if let Some(s) = start {
        out.push((s, &line[s..]));
    }
    out
}

/// One `LIST` line, Unix (`drwxr-xr-x 2 me staff 4096 Jan  2 10:30 name`)
/// or Windows (`01-02-24  10:30AM  <DIR>  name`); `now` decides the year
/// of recent Unix dates, which have none.
pub fn list_line(line: &str, now: i64) -> Option<RemoteEntry> {
    let w = words(line);
    if w.len() >= 4 && w[0].1.len() == 8 && w[0].1.as_bytes()[2] == b'-' && w[1].1.len() >= 6 {
        return dos_line(line, &w);
    }
    let kind = line.chars().next()?;
    if !"-dlbcps".contains(kind) {
        return None;
    }
    // The month, after the size; owner and group may be missing or numeric.
    let m = w.iter().position(|(_, word)| MONTHS.contains(&word.to_ascii_lowercase().as_str()) && word.len() == 3)?;
    if m < 2 || m + 3 >= w.len() {
        return None;
    }
    let size: Option<u64> = w[m - 1].1.parse().ok();
    let month = MONTHS.iter().position(|mo| w[m].1.eq_ignore_ascii_case(mo))? as i64 + 1;
    let day: i64 = w[m + 1].1.parse().ok()?;
    let (year, hour, minute) = match w[m + 2].1.split_once(':') {
        Some((h, mi)) => {
            let (h, mi) = (h.parse().ok()?, mi.parse().ok()?);
            // Without a year: the last such date up to about now.
            let this = now.div_euclid(86_400 * 36525 / 100) + 1970;
            let year = (this - 1..=this + 1).rev().find(|&y| time(y, month, day, h, mi, 0).is_some_and(|t| t <= now + 2 * 86_400)).unwrap_or(this);
            (year, h, mi)
        }
        None => (w[m + 2].1.parse().ok()?, 0, 0),
    };
    let mut name = &line[w[m + 3].0..];
    let link = kind == 'l';
    if link {
        name = name.split(" -> ").next().unwrap_or(name);
    }
    let directory = kind == 'd';
    let entry = RemoteEntry {
        name: name.to_owned(),
        directory,
        size: if directory { None } else { size },
        mtime: time(year, month, day, hour, minute, 0),
        link,
    };
    (!entry.name.is_empty() && entry.name != "." && entry.name != "..").then_some(entry)
}

fn dos_line(line: &str, w: &[(usize, &str)]) -> Option<RemoteEntry> {
    let date: Vec<i64> = w[0].1.split('-').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let [month, day, year] = date[..] else { return None };
    let year = if year < 70 { 2000 + year } else if year < 100 { 1900 + year } else { year };
    let clock = w[1].1.to_ascii_uppercase();
    let pm = clock.ends_with("PM");
    let (h, mi) = clock.trim_end_matches(['A', 'P', 'M']).split_once(':')?;
    let mut hour: i64 = h.parse().ok()?;
    if pm && hour < 12 {
        hour += 12;
    } else if !pm && hour == 12 && clock.ends_with("AM") {
        hour = 0;
    }
    let directory = w[2].1.eq_ignore_ascii_case("<DIR>");
    let size = if directory { None } else { Some(w[2].1.replace(',', "").parse().ok()?) };
    let name = &line[w[3].0..];
    Some(RemoteEntry { name: name.to_owned(), directory, size, mtime: time(year, month, day, hour, mi.parse().ok()?, 0), link: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000; // 2023-11-14

    #[test]
    fn times() {
        assert_eq!(timeval("20231114221320"), Some(1_700_000_000));
        assert_eq!(timeval("20231114221320.123"), Some(1_700_000_000));
        assert_eq!(timeval("2023111422132"), None);
        assert_eq!(format_timeval(1_700_000_000), "20231114221320");
        assert_eq!(format_timeval(0), "19700101000000");
        assert_eq!(format_timeval(951_782_400), "20000229000000");
    }

    #[test]
    fn mlsd() {
        let file = mlsd_line("type=file;size=1234;modify=20231114221320;UNIX.mode=0644; my file.txt").unwrap();
        assert_eq!((file.name.as_str(), file.directory, file.size, file.mtime), ("my file.txt", false, Some(1234), Some(NOW)));
        let dir = mlsd_line("Type=dir;Modify=20231114221320; docs").unwrap();
        assert!(dir.directory && dir.size.is_none());
        assert!(mlsd_line("type=cdir;modify=20231114221320; .").is_none());
        assert!(mlsd_line("type=pdir; ..").is_none());
        assert!(mlsd_line("type=OS.unix=slink:/etc;size=4; link").unwrap().link);
        // A name with a leading space keeps it.
        assert_eq!(mlsd_line("type=file;  spaced").unwrap().name, " spaced");
    }

    #[test]
    fn unix_lines() {
        let file = list_line("-rw-r--r--    1 1000     1000         5120 Nov 14 22:13 report 2023.pdf", NOW).unwrap();
        assert_eq!((file.name.as_str(), file.size, file.mtime), ("report 2023.pdf", Some(5120), Some(NOW - 20)));
        let old = list_line("drwxr-xr-x  2 me staff 4096 Mar  1  2019 photos", NOW).unwrap();
        assert!(old.directory && old.size.is_none());
        assert_eq!(old.mtime, time(2019, 3, 1, 0, 0, 0));
        // A recent date later in the year than now is last year's.
        let december = list_line("-rw-r--r-- 1 me staff 1 Dec 24 10:00 gift", NOW).unwrap();
        assert_eq!(december.mtime, time(2022, 12, 24, 10, 0, 0));
        let link = list_line("lrwxrwxrwx 1 root root 7 Jan  1  2020 www -> /var/www", NOW).unwrap();
        assert!(link.link && link.name == "www");
        // No group column (some servers).
        assert_eq!(list_line("-rw-r--r-- 1 ftp 42 Jan 01 2020 a", NOW).unwrap().size, Some(42));
        assert!(list_line("total 24", NOW).is_none());
        assert!(list_line("drwxr-xr-x 2 me staff 4096 Nov 14 22:13 .", NOW).is_none());
    }

    #[test]
    fn windows_lines() {
        let dir = list_line("11-14-23  10:13PM       <DIR>          Program Files", NOW).unwrap();
        assert!(dir.directory);
        assert_eq!((dir.name.as_str(), dir.mtime), ("Program Files", Some(NOW - 20)));
        let file = list_line("01-02-99  12:05AM            1,234,567 setup.exe", NOW).unwrap();
        assert_eq!((file.size, file.mtime), (Some(1_234_567), time(1999, 1, 2, 0, 5, 0)));
    }
}
