//! Path helpers that work for any plugin's path space, given its separator.
//!
//! Conventions shared with plugins:
//! * `""` is a virtual root above drive roots (Windows drive list).
//! * Drive roots look like `C:\`; the Unix root is `/`.

/// Joins a directory path and a child name.
pub fn join(base: &str, name: &str, sep: &str) -> String {
    if base.is_empty() {
        name.to_owned()
    } else if base.ends_with(sep) {
        format!("{base}{name}")
    } else {
        format!("{base}{sep}{name}")
    }
}

fn is_drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Parent directory, or `None` at the top.
pub fn parent(path: &str, sep: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let trimmed = path.trim_end_matches(sep);
    if trimmed.is_empty() {
        return None; // "/"
    }
    if is_drive(trimmed) {
        return Some(String::new()); // "C:\" -> drive list
    }
    match trimmed.rfind(sep) {
        Some(0) => Some(sep.to_owned()),
        Some(i) => {
            let p = &trimmed[..i];
            if is_drive(p) {
                Some(format!("{p}{sep}"))
            } else {
                Some(p.to_owned())
            }
        }
        None => None,
    }
}

/// The name under which `path` appears in its parent's listing.
pub fn file_name(path: &str, sep: &str) -> String {
    let trimmed = path.trim_end_matches(sep);
    match trimmed.rfind(sep) {
        Some(i) => trimmed[i + 1..].to_owned(),
        None if is_drive(trimmed) => format!("{trimmed}{sep}"),
        None => trimmed.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix() {
        assert_eq!(join("/", "home", "/"), "/home");
        assert_eq!(join("/home", "me", "/"), "/home/me");
        assert_eq!(parent("/home/me", "/").as_deref(), Some("/home"));
        assert_eq!(parent("/home", "/").as_deref(), Some("/"));
        assert_eq!(parent("/", "/"), None);
        assert_eq!(file_name("/home/me/", "/"), "me");
    }

    #[test]
    fn windows() {
        let s = "\\";
        assert_eq!(join("", "C:\\", s), "C:\\");
        assert_eq!(join("C:\\", "Users", s), "C:\\Users");
        assert_eq!(join("C:\\Users", "me", s), "C:\\Users\\me");
        assert_eq!(parent("C:\\Users\\me", s).as_deref(), Some("C:\\Users"));
        assert_eq!(parent("C:\\Users", s).as_deref(), Some("C:\\"));
        assert_eq!(parent("C:\\", s).as_deref(), Some(""));
        assert_eq!(parent("", s), None);
        assert_eq!(file_name("C:\\Users", s), "Users");
        assert_eq!(file_name("C:\\", s), "C:\\");
    }
}
