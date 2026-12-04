//! Path normalization for the local file system plugin.
//!
//! Every `list` request goes through [`normalize`]; the result is what the
//! client shows, caches and saves. The rules are lexical — `..` is resolved
//! textually, symbolic links and junctions stay as the user entered them
//! (like a shell's `cd`). On Windows the folder names additionally get the
//! letter case they really have on disk.

/// Which path syntax to apply (a parameter so both can be tested anywhere).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    Windows,
    Unix,
}

impl Style {
    pub fn native() -> Style {
        if cfg!(windows) {
            Style::Windows
        } else {
            Style::Unix
        }
    }

    fn sep(self) -> char {
        match self {
            Style::Windows => '\\',
            Style::Unix => '/',
        }
    }
}

/// Normalizes `path`:
///
/// * `~` and `~/…` expand to `home`;
/// * relative paths are resolved against `base` (an already-normalized path);
/// * `.` components, repeated and trailing separators are removed, `..`
///   removes the previous component (never going above the root);
/// * Windows: `/` becomes `\`, the drive letter is upper-case, `C:` and
///   `C:foo` mean `C:\` and `C:\foo`, `\foo` is on `base`'s drive, `\\?\`
///   prefixes are dropped, UNC paths (`\\server\share\…`) are kept, and
///   `\\server` alone is a server (the list of its shares);
/// * `""` is the virtual top level (Windows drive list; `/` on Unix).
pub fn normalize(path: &str, base: Option<&str>, home: &str, style: Style) -> Result<String, String> {
    let sep = style.sep();
    let mut p: String = if style == Style::Windows { path.replace('/', "\\") } else { path.to_owned() };

    if p.is_empty() {
        return Ok(if style == Style::Windows { String::new() } else { "/".into() });
    }
    if p == "~" || p.starts_with(&format!("~{sep}")) {
        p = format!("{home}{}", &p[1..]);
    }

    let (root, rest): (String, String) = match style {
        Style::Unix => {
            if let Some(rest) = p.strip_prefix('/') {
                ("/".into(), rest.to_owned())
            } else {
                return relative(&p, base, home, style);
            }
        }
        Style::Windows => {
            // \\?\C:\…  and  \\?\UNC\server\share\…  (verbatim prefixes)
            if let Some(v) = p.strip_prefix(r"\\?\") {
                let v = match v.strip_prefix(r"UNC\") {
                    Some(unc) => format!(r"\\{unc}"),
                    None => v.to_owned(),
                };
                return normalize(&v, base, home, style);
            }
            if let Some(unc) = p.strip_prefix(r"\\") {
                let parts: Vec<&str> = unc.split('\\').filter(|s| !s.is_empty()).collect();
                match parts.len() {
                    0 => return Err("Incomplete network path (expected \\\\server)".into()),
                    // A server: listed as its shares (see `unc_server`).
                    1 => return Ok(format!(r"\\{}", parts[0])),
                    _ => {}
                }
                (format!(r"\\{}\{}", parts[0], parts[1]), parts[2..].join("\\"))
            } else if p.len() >= 2 && p.as_bytes()[0].is_ascii_alphabetic() && p.as_bytes()[1] == b':' {
                let drive = format!("{}:", (p.as_bytes()[0] as char).to_ascii_uppercase());
                (drive, p[2..].to_owned()) // "C:foo" is treated as "C:\foo"
            } else if p.starts_with('\\') {
                // Root of the current drive.
                match base.and_then(drive_of) {
                    Some(d) => (d, p.clone()),
                    None => return Err("Path needs a drive letter, e.g. C:\\".into()),
                }
            } else {
                return relative(&p, base, home, style);
            }
        }
    };

    let mut parts: Vec<&str> = Vec::new();
    for c in rest.split(sep) {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }

    Ok(match style {
        Style::Unix => format!("/{}", parts.join("/")),
        Style::Windows if root.starts_with(r"\\") => {
            if parts.is_empty() {
                root
            } else {
                format!(r"{root}\{}", parts.join("\\"))
            }
        }
        Style::Windows => format!(r"{root}\{}", parts.join("\\")),
    })
}

/// The server's name if `path` (normalized) is a server, `\\server`,
/// rather than a share or a folder in one. (Listing servers is Windows'.)
#[cfg(any(windows, test))]
pub fn unc_server(path: &str) -> Option<&str> {
    let s = path.strip_prefix(r"\\")?;
    (!s.is_empty() && !s.contains('\\')).then_some(s)
}

/// The parent of a network root: `\\server\share` → `\\server`, and
/// `\\server` → `""` (the drive list). `None` for any other path.
pub fn unc_root_parent(path: &str) -> Option<String> {
    let s = path.strip_prefix(r"\\")?;
    let parts: Vec<&str> = s.split('\\').filter(|p| !p.is_empty()).collect();
    match parts.len() {
        1 => Some(String::new()),
        2 => Some(format!(r"\\{}", parts[0])),
        _ => None,
    }
}

fn relative(p: &str, base: Option<&str>, home: &str, style: Style) -> Result<String, String> {
    match base {
        Some(b) if !b.is_empty() => normalize(&format!("{b}{}{p}", style.sep()), None, home, style),
        _ => Err(format!("Not a full path: {p}")),
    }
}

fn drive_of(base: &str) -> Option<String> {
    let b = base.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':').then(|| base[..2].to_ascii_uppercase())
}

/// Windows: gives every folder name the letter case it has on disk
/// (`c:\users\PATOP` → `C:\Users\patop`). Names that can't be looked up
/// (missing, no access) are kept as typed.
#[cfg(windows)]
pub fn fix_case(path: &str) -> String {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct FindData {
        attributes: u32,
        created: FileTime,
        accessed: FileTime,
        written: FileTime,
        size_high: u32,
        size_low: u32,
        reserved0: u32,
        reserved1: u32,
        file_name: [u16; 260],
        alternate_name: [u16; 14],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn FindFirstFileW(name: *const u16, data: *mut FindData) -> isize;
        fn FindClose(handle: isize) -> i32;
    }
    const INVALID_HANDLE_VALUE: isize = -1;

    // Only plain drive paths of normal length; UNC shares are left alone.
    let b = path.as_bytes();
    if !(b.len() > 3 && b[1] == b':' && b[2] == b'\\') || path.len() > 240 || path.contains(['*', '?']) {
        return path.to_owned();
    }
    let mut out = path[..2].to_owned();
    for comp in path[3..].split('\\') {
        let candidate = format!(r"{out}\{comp}");
        let wide: Vec<u16> = OsStr::new(&candidate).encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` is NUL-terminated and `data` is a valid, writable
        // WIN32_FIND_DATAW; the handle is closed before leaving the block.
        let real = unsafe {
            let mut data: FindData = std::mem::zeroed();
            let h = FindFirstFileW(wide.as_ptr(), &mut data);
            if h == INVALID_HANDLE_VALUE {
                None
            } else {
                FindClose(h);
                let len = data.file_name.iter().position(|&c| c == 0).unwrap_or(data.file_name.len());
                Some(String::from_utf16_lossy(&data.file_name[..len]))
            }
        };
        let name = match real {
            Some(r) if r.eq_ignore_ascii_case(comp) || r.to_lowercase() == comp.to_lowercase() => r,
            _ => comp.to_owned(),
        };
        out = format!(r"{out}\{name}");
    }
    out
}

#[cfg(not(windows))]
pub fn fix_case(path: &str) -> String {
    path.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(p: &str, base: Option<&str>) -> Result<String, String> {
        normalize(p, base, r"C:\Users\me", Style::Windows)
    }

    fn u(p: &str, base: Option<&str>) -> Result<String, String> {
        normalize(p, base, "/home/me", Style::Unix)
    }

    #[test]
    fn windows() {
        assert_eq!(w(r"C:\Users\me", None).unwrap(), r"C:\Users\me");
        assert_eq!(w(r"c:/users//me/", None).unwrap(), r"C:\users\me");
        assert_eq!(w(r"C:\Windows\.\System32\..\Fonts", None).unwrap(), r"C:\Windows\Fonts");
        assert_eq!(w(r"C:\..\..", None).unwrap(), r"C:\");
        assert_eq!(w("c:", None).unwrap(), r"C:\");
        assert_eq!(w(r"d:\", None).unwrap(), r"D:\");
        assert_eq!(w("C:foo", None).unwrap(), r"C:\foo");
        assert_eq!(w("", None).unwrap(), "");
        assert_eq!(w("~", None).unwrap(), r"C:\Users\me");
        assert_eq!(w("~/dev/xcmd", None).unwrap(), r"C:\Users\me\dev\xcmd");
        assert_eq!(w(r"..\docs", Some(r"C:\src\xcmd")).unwrap(), r"C:\src\docs");
        assert_eq!(w("sub", Some(r"D:\")).unwrap(), r"D:\sub");
        assert_eq!(w(r"\Temp", Some(r"D:\work")).unwrap(), r"D:\Temp");
        assert_eq!(w(r"\\?\C:\Very\Long", None).unwrap(), r"C:\Very\Long");
        assert_eq!(w(r"\\server\share\a\..\b\", None).unwrap(), r"\\server\share\b");
        assert_eq!(w(r"\\?\UNC\server\share\x", None).unwrap(), r"\\server\share\x");
        assert_eq!(w(r"//server/share", None).unwrap(), r"\\server\share");
        assert_eq!(w(r"\\data\data\x", None).unwrap(), r"\\data\data\x");
        assert!(w("relative", None).is_err());
        assert!(w(r"\Temp", None).is_err());
        assert_eq!(w(r"\\server", None).unwrap(), r"\\server");
        assert_eq!(w(r"\\server\", None).unwrap(), r"\\server");
        assert_eq!(w(r"//server/", None).unwrap(), r"\\server");
        assert_eq!(w(r"\\?\UNC\server", None).unwrap(), r"\\server");
        assert!(w(r"\\", None).is_err());
    }

    #[test]
    fn network_roots() {
        assert_eq!(unc_server(r"\\incoming"), Some("incoming"));
        assert_eq!(unc_server(r"\\incoming\incoming"), None);
        assert_eq!(unc_server(r"C:\"), None);
        assert_eq!(unc_server(""), None);
        assert_eq!(unc_root_parent(r"\\srv\share").as_deref(), Some(r"\\srv"));
        assert_eq!(unc_root_parent(r"\\srv\share\").as_deref(), Some(r"\\srv"));
        assert_eq!(unc_root_parent(r"\\srv").as_deref(), Some(""));
        assert_eq!(unc_root_parent(r"\\srv\share\x"), None);
        assert_eq!(unc_root_parent(r"C:\x"), None);
    }

    #[test]
    fn unix() {
        assert_eq!(u("/home/me", None).unwrap(), "/home/me");
        assert_eq!(u("//home///me/", None).unwrap(), "/home/me");
        assert_eq!(u("/a/./b/../c", None).unwrap(), "/a/c");
        assert_eq!(u("/../..", None).unwrap(), "/");
        assert_eq!(u("", None).unwrap(), "/");
        assert_eq!(u("~", None).unwrap(), "/home/me");
        assert_eq!(u("~/src", None).unwrap(), "/home/me/src");
        assert_eq!(u("../docs", Some("/home/me/src")).unwrap(), "/home/me/docs");
        assert_eq!(u(" spaced ", Some("/x")).unwrap(), "/x/ spaced ", "names are not trimmed");
        assert_eq!(u("~user", Some("/x")).unwrap(), "/x/~user", "only ~ and ~/ expand");
        assert!(u("relative", None).is_err());
    }

    #[test]
    fn idempotent() {
        for p in [r"C:\", r"C:\a\b", "", r"\\s", r"\\s\h", r"\\s\h\x"] {
            assert_eq!(w(&w(p, None).unwrap(), None).unwrap(), w(p, None).unwrap(), "{p}");
        }
        for p in ["/", "/a/b"] {
            assert_eq!(u(&u(p, None).unwrap(), None).unwrap(), u(p, None).unwrap(), "{p}");
        }
    }
}
