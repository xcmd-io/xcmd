//! The path in a panel's header, as breadcrumbs: one part for each folder
//! above (a click goes there), and the path edited in place, with the
//! names of folders to complete it from.

use xcmd_core::path;

/// One part of the path in a panel's header: a folder to go to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Crumb {
    pub label: String,
    /// Where it is: the plugin (an archive's container is another one)
    /// and the path in it.
    pub plugin: usize,
    pub path: String,
    /// Its name in the folder above it: the cursor goes there when that
    /// folder is shown from this one.
    pub name: String,
    /// The path as shown and copied (with an archive's own path before it).
    pub display: String,
    /// The separator of its plugin's paths (for the paths of its folders).
    pub sep: String,
}

/// The menu of a folder's folders, from a click on the separator after
/// it in the path: the folder, and its folders' names once listed.
pub struct FolderMenu {
    pub plugin: usize,
    pub dir: String,
    pub names: Option<Vec<String>>,
    /// The names came: the menu is measured again (its size was
    /// that of "Reading…").
    pub resize: bool,
    /// The folder picked with ↓ / ↑ (first, the one on the path).
    pub picked: Option<usize>,
}

/// A place in one plugin's path space, to split into crumbs.
pub struct Level<'a> {
    pub plugin: usize,
    pub path: &'a str,
    pub sep: &'a str,
    /// Local paths: the top is a drive (`C:\`) or `/`, not the plugin's list.
    pub local: bool,
    /// The plugin's top level (its list, or the drives).
    pub root_name: &'a str,
    /// Mounted from a file in another plugin: the file's name and its
    /// path as shown there. The top is then `sep`, the file itself.
    pub mount: Option<(&'a str, &'a str)>,
}

/// The crumbs of `level`, the top first.
pub fn crumbs(level: &Level) -> Vec<Crumb> {
    let sep = level.sep;
    let crumb = |p: &str, label: String, name: String, display: String| Crumb {
        label,
        plugin: level.plugin,
        path: p.to_owned(),
        name,
        display,
        sep: sep.to_owned(),
    };
    let mut out = Vec::new();
    if let Some((file, file_display)) = level.mount {
        // Inside an archive: its folders, up to its top, the file.
        let mut p = if level.path.is_empty() { sep.to_owned() } else { level.path.to_owned() };
        loop {
            if p == sep {
                out.push(crumb(&p, file.to_owned(), file.to_owned(), file_display.to_owned()));
                break;
            }
            let name = path::file_name(&p, sep);
            out.push(crumb(&p, name.clone(), name, format!("{file_display}:{p}")));
            match path::parent(&p, sep) {
                Some(q) if !q.is_empty() => p = q,
                _ => p = sep.to_owned(),
            }
        }
    } else {
        let root = || crumb("", level.root_name.to_owned(), String::new(), level.root_name.to_owned());
        let mut p = level.path.to_owned();
        loop {
            if p.is_empty() {
                // A local plugin's drive list isn't shown as a part: the
                // icon before the path opens it.
                if !level.local || out.is_empty() {
                    out.push(root());
                }
                break;
            }
            // A remote plugin's `/` is its list (SFTP's connections).
            if !level.local && p == sep {
                out.push(root());
                break;
            }
            let name = path::file_name(&p, sep);
            let label = if p == sep {
                p.clone()
            } else if name.ends_with(sep) {
                name.trim_end_matches(sep).to_owned() // a drive: `C:`
            } else {
                name.clone()
            };
            out.push(crumb(&p, label, name, p.clone()));
            match path::parent(&p, sep) {
                Some(q) => p = q,
                None if level.local => break,
                None => p = String::new(),
            }
        }
    }
    out.reverse();
    out
}

/// Where each crumb's name is in `text`, the path as shown: byte ranges,
/// for the crumbs to be parts of the plain text (none for a crumb not
/// in it). Each crumb's path as shown starts the text, its name ending it;
/// a remote plugin's list is the `/` the text starts with.
pub fn spans(text: &str, all: &[Crumb], sep: &str) -> Vec<Option<std::ops::Range<usize>>> {
    all.iter()
        .map(|c| {
            if c.path.is_empty() && !text.starts_with(c.display.as_str()) {
                return text.starts_with(sep).then_some(0..sep.len());
            }
            if !text.starts_with(c.display.as_str()) {
                return None;
            }
            let mut end = c.display.len();
            if end > sep.len() && c.display.ends_with(sep) {
                end -= sep.len(); // a drive: `C:` of `C:\`
            }
            let start = end.checked_sub(c.label.len())?;
            (text.get(start..end) == Some(c.label.as_str())).then_some(start..end)
        })
        .collect()
}

/// The separators in the path as shown, between the parts of crumbs `k`
/// and `k + 1` (from [`spans`]): `(k, its bytes)`. None where the parts
/// touch (`/home`: the top `/` is a part itself).
pub fn separators(spans: &[Option<std::ops::Range<usize>>]) -> Vec<(usize, std::ops::Range<usize>)> {
    spans
        .windows(2)
        .enumerate()
        .filter_map(|(k, pair)| match pair {
            [Some(a), Some(b)] if b.start > a.end => Some((k, a.end..b.start)),
            _ => None,
        })
        .collect()
}

/// Where the cursor goes in the path being edited, `edited` (the panel's
/// own path), for a click at byte `at` of `text`, the path as shown (which
/// ends with it, after an archive's own path): a character index.
pub fn edit_cursor(text: &str, edited: &str, at: usize) -> usize {
    if !text.ends_with(edited) {
        return edited.chars().count();
    }
    let prefix = text.len() - edited.len();
    let at = at.saturating_sub(prefix).min(edited.len());
    edited.get(..at).map_or(0, |s| s.chars().count())
}

/// The separator a typed path's last part follows (its bytes), for the
/// suggestions to show under it; none for a name with no folder typed.
pub fn last_separator(text: &str, sep: &str) -> Option<std::ops::Range<usize>> {
    let end = text.len() - split(text, sep, "").1.len();
    let head = &text[..end];
    if head.ends_with(sep) {
        Some(end - sep.len()..end)
    } else if sep == "\\" && head.ends_with('/') {
        Some(end - 1..end)
    } else {
        None
    }
}

/// What typed text completes: the folder to list (as typed), and the
/// start of a name in it. Text with no separator is a name in `base`.
/// On Windows `/` separates too.
pub fn split(text: &str, sep: &str, base: &str) -> (String, String) {
    let cut = text.rfind(sep).map(|i| (i, sep.len()));
    let slash = (sep == "\\").then(|| text.rfind('/').map(|i| (i, 1))).flatten();
    let cut = match (cut, slash) {
        (Some(a), Some(b)) => Some(if a.0 > b.0 { a } else { b }),
        (a, b) => a.or(b),
    };
    match cut {
        None => (base.to_owned(), text.to_owned()),
        Some((i, len)) => {
            let dir = &text[..i];
            // `/`, `C:\`: the separator is part of the top's path.
            let dir = if dir.is_empty() || (dir.len() == 2 && dir.ends_with(':')) { &text[..i + len] } else { dir };
            (dir.to_owned(), text[i + len..].to_owned())
        }
    }
}

/// The names that start with `prefix` (any case), sorted.
pub fn matching(names: &[String], prefix: &str) -> Vec<String> {
    let lower = prefix.to_lowercase();
    let mut out: Vec<String> = names.iter().filter(|n| n.to_lowercase().starts_with(&lower) && *n != prefix).cloned().collect();
    out.sort_by_key(|n| n.to_lowercase());
    out
}

/// The text with its last part replaced by `name`, and the separator
/// after it (as typed, else `sep`), for the next part to complete.
pub fn completed(text: &str, sep: &str, name: &str) -> String {
    let typed_sep = if sep == "\\" && text.rfind('/') > text.rfind(sep) { "/" } else { sep };
    // What is before the name, its separator included.
    let keep = &text[..text.len() - split(text, sep, "").1.len()];
    format!("{keep}{name}{typed_sep}")
}

/// A path as typed, without the separator a taken suggestion left at its
/// end; the top's (`/`, `C:\`) stays.
pub fn without_trailing_sep(text: &str, sep: &str) -> String {
    let stripped = text.strip_suffix(sep).or_else(|| (sep == "\\").then(|| text.strip_suffix('/')).flatten());
    match stripped {
        Some(s) if !s.is_empty() && !s.ends_with(':') => s.to_owned(),
        _ => text.to_owned(),
    }
}

/// The path being edited in place of the crumbs.
pub struct PathEdit {
    pub text: String,
    /// Just opened: the field takes the focus, the text selected.
    pub(crate) fresh: bool,
    /// The cursor goes to the end of the text (after a suggestion was taken).
    pub(crate) to_end: bool,
    /// Opened with the cursor here (a character index), not all selected.
    pub(crate) cursor: Option<usize>,
    /// The user typed: suggestions show.
    pub(crate) suggest: bool,
    /// The folder the names are for, and its folders' names.
    names: Option<(String, Vec<String>)>,
    /// The folder whose names were asked for (once each).
    asked: Option<String>,
    /// The suggestion picked with ↓ / ↑.
    pub(crate) picked: Option<usize>,
    /// The suggestions shown last: the list is measured again when they
    /// change.
    pub(crate) shown: Vec<String>,
}

impl PathEdit {
    pub fn new(text: String) -> Self {
        PathEdit { text, fresh: true, to_end: false, cursor: None, suggest: false, names: None, asked: None, picked: None, shown: Vec::new() }
    }

    /// Opened with the cursor at character `cursor`.
    pub fn at(text: String, cursor: usize) -> Self {
        PathEdit { cursor: Some(cursor), ..Self::new(text) }
    }

    /// The folder `dir`'s folders, as listed: what it completes from.
    pub fn set_names(&mut self, dir: String, names: Vec<String>) {
        self.names = Some((dir, names));
    }

    /// The folder to complete in, if its names are not known yet and
    /// haven't been asked for: asked for now.
    pub fn wanted(&mut self, sep: &str, base: &str) -> Option<String> {
        if !self.suggest {
            return None;
        }
        let (dir, _) = split(&self.text, sep, base);
        if self.names.as_ref().is_some_and(|(d, _)| *d == dir) || self.asked.as_deref() == Some(dir.as_str()) {
            return None;
        }
        self.asked = Some(dir.clone());
        Some(dir)
    }

    /// What it suggests now.
    pub fn suggestions(&self, sep: &str, base: &str) -> Vec<String> {
        if !self.suggest {
            return Vec::new();
        }
        let (dir, prefix) = split(&self.text, sep, base);
        match &self.names {
            Some((d, names)) if *d == dir => matching(names, &prefix),
            _ => Vec::new(),
        }
    }

    /// Takes suggestion `name`: the text goes on after it.
    pub fn take(&mut self, sep: &str, name: &str) {
        self.text = completed(&self.text, sep, name);
        self.picked = None;
        self.to_end = true;
    }

    /// The text was changed by typing.
    pub fn typed(&mut self) {
        self.suggest = true;
        self.picked = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level<'a>(path: &'a str, sep: &'a str, local: bool) -> Level<'a> {
        Level { plugin: 3, path, sep, local, root_name: "Root", mount: None }
    }

    fn labels(c: &[Crumb]) -> Vec<&str> {
        c.iter().map(|c| c.label.as_str()).collect()
    }

    fn paths(c: &[Crumb]) -> Vec<&str> {
        c.iter().map(|c| c.path.as_str()).collect()
    }

    #[test]
    fn local_paths_split_at_each_folder_up_to_the_drive_or_root() {
        let c = crumbs(&level("C:\\Home\\dev", "\\", true));
        assert_eq!(labels(&c), ["C:", "Home", "dev"]);
        assert_eq!(paths(&c), ["C:\\", "C:\\Home", "C:\\Home\\dev"]);
        assert_eq!(c[1].name, "Home");
        assert_eq!(c[0].name, "C:\\");
        assert_eq!(c[2].display, "C:\\Home\\dev");
        let c = crumbs(&level("C:\\", "\\", true));
        assert_eq!(labels(&c), ["C:"]);
        let c = crumbs(&level("/home/me", "/", true));
        assert_eq!(labels(&c), ["/", "home", "me"]);
        assert_eq!(paths(&c), ["/", "/home", "/home/me"]);
        // The drive list itself.
        let c = crumbs(&level("", "\\", true));
        assert_eq!(labels(&c), ["Root"]);
        assert_eq!(paths(&c), [""]);
    }

    #[test]
    fn remote_paths_start_at_the_plugins_list() {
        let c = crumbs(&level("/server/home", "/", false));
        assert_eq!(labels(&c), ["Root", "server", "home"]);
        assert_eq!(paths(&c), ["", "/server", "/server/home"]);
        assert_eq!(c[0].display, "Root");
        let c = crumbs(&level("", "/", false));
        assert_eq!(labels(&c), ["Root"]);
    }

    #[test]
    fn an_archives_folders_follow_the_file() {
        let c = crumbs(&Level { mount: Some(("a.zip", "C:\\x\\a.zip")), ..level("/inner/deep", "/", false) });
        assert_eq!(labels(&c), ["a.zip", "inner", "deep"]);
        assert_eq!(paths(&c), ["/", "/inner", "/inner/deep"]);
        assert_eq!(c[0].name, "a.zip");
        assert_eq!(c[0].display, "C:\\x\\a.zip");
        assert_eq!(c[2].display, "C:\\x\\a.zip:/inner/deep");
        let c = crumbs(&Level { mount: Some(("a.zip", "/a.zip")), ..level("/", "/", false) });
        assert_eq!(labels(&c), ["a.zip"]);
    }

    #[test]
    fn crumbs_are_found_in_the_path_as_shown() {
        let c = crumbs(&level("C:\\Home\\dev", "\\", true));
        assert_eq!(spans("C:\\Home\\dev", &c, "\\"), [Some(0..2), Some(3..7), Some(8..11)]);
        let c = crumbs(&level("/home/me", "/", true));
        assert_eq!(spans("/home/me", &c, "/"), [Some(0..1), Some(1..5), Some(6..8)]);
        // A remote plugin's list: the first `/`.
        let c = crumbs(&level("/server/home", "/", false));
        assert_eq!(spans("/server/home", &c, "/"), [Some(0..1), Some(1..7), Some(8..12)]);
        let c = crumbs(&level("", "/", false));
        assert_eq!(spans("Root", &c, "/"), [Some(0..4)]);
        // In an archive: its folders after the file's path.
        let c = crumbs(&Level { mount: Some(("a.zip", "C:\\x\\a.zip")), ..level("/in", "/", false) });
        let text = "C:\\x\\a.zip:/in";
        assert_eq!(spans(text, &c, "/"), [Some(5..10), Some(12..14)]);
        assert_eq!(&text[5..10], "a.zip");
        // Not in the text: not a part of it.
        assert_eq!(spans("elsewhere", &c, "/"), [None, None]);
    }

    #[test]
    fn separators_lie_between_the_parts() {
        let c = crumbs(&level("C:\\Home\\dev", "\\", true));
        assert_eq!(separators(&spans("C:\\Home\\dev", &c, "\\")), [(0, 2..3), (1, 7..8)]);
        assert_eq!(c[1].sep, "\\");
        // The top `/` touches the next part.
        let c = crumbs(&level("/home/me", "/", true));
        assert_eq!(separators(&spans("/home/me", &c, "/")), [(1, 5..6)]);
        // An archive's `:/` follows the file.
        let c = crumbs(&Level { mount: Some(("a.zip", "/a.zip")), ..level("/in", "/", false) });
        assert_eq!(separators(&spans("/a.zip:/in", &c, "/")), [(0, 6..8)]);
        assert!(separators(&[Some(0..1), None, Some(3..4)]).is_empty());
    }

    #[test]
    fn a_double_click_puts_the_cursor_where_it_was() {
        assert_eq!(edit_cursor("C:\\Home\\dev", "C:\\Home\\dev", 5), 5);
        assert_eq!(edit_cursor("/a.zip:/in/deep", "/in/deep", 10), 3);
        assert_eq!(edit_cursor("/a.zip:/in/deep", "/in/deep", 2), 0, "in the archive's own path");
        assert_eq!(edit_cursor("/čo/x", "/čo/x", 4), 3, "characters, not bytes");
        assert_eq!(edit_cursor("Drives", "", 3), 0);
    }

    #[test]
    fn suggestions_go_under_the_last_separator_typed() {
        assert_eq!(last_separator("C:\\Home\\de", "\\"), Some(7..8));
        assert_eq!(last_separator("C:/Home/de", "\\"), Some(7..8));
        assert_eq!(last_separator("/home/", "/"), Some(5..6));
        assert_eq!(last_separator("/ho", "/"), Some(0..1));
        assert_eq!(last_separator("src", "/"), None);
    }

    #[test]
    fn typed_paths_split_into_folder_and_name() {
        assert_eq!(split("C:\\Home\\de", "\\", "B"), ("C:\\Home".into(), "de".into()));
        assert_eq!(split("C:\\Ho", "\\", "B"), ("C:\\".into(), "Ho".into()));
        assert_eq!(split("C:/Home/de", "\\", "B"), ("C:/Home".into(), "de".into()));
        assert_eq!(split("C:\\Home/de", "\\", "B"), ("C:\\Home".into(), "de".into()));
        assert_eq!(split("/ho", "/", "B"), ("/".into(), "ho".into()));
        assert_eq!(split("/home/", "/", "B"), ("/home".into(), String::new()));
        assert_eq!(split("sr", "/", "/base"), ("/base".into(), "sr".into()));
    }

    #[test]
    fn suggestions_match_the_start_of_names_in_any_case() {
        let names: Vec<String> = ["src", "Docs", "dev", "target"].map(String::from).into();
        assert_eq!(matching(&names, "d"), ["dev", "Docs"]);
        assert_eq!(matching(&names, "DO"), ["Docs"]);
        assert_eq!(matching(&names, "src"), Vec::<String>::new(), "typed in full");
        assert_eq!(matching(&names, "").len(), 4);
    }

    #[test]
    fn a_taken_suggestion_replaces_the_last_part() {
        assert_eq!(completed("C:\\Home\\de", "\\", "dev"), "C:\\Home\\dev\\");
        assert_eq!(completed("C:/Home/de", "\\", "dev"), "C:/Home/dev/");
        assert_eq!(completed("/ho", "/", "home"), "/home/");
        assert_eq!(completed("/home/", "/", "me"), "/home/me/");
        assert_eq!(completed("sr", "/", "src"), "src/");
    }

    #[test]
    fn a_path_goes_without_the_separator_left_at_its_end() {
        assert_eq!(without_trailing_sep("C:\\Home\\dev\\", "\\"), "C:\\Home\\dev");
        assert_eq!(without_trailing_sep("C:/Home/", "\\"), "C:/Home");
        assert_eq!(without_trailing_sep("C:\\", "\\"), "C:\\");
        assert_eq!(without_trailing_sep("/", "/"), "/");
        assert_eq!(without_trailing_sep("/home/me/", "/"), "/home/me");
        assert_eq!(without_trailing_sep("/home", "/"), "/home");
    }

    #[test]
    fn editing_asks_for_each_folder_once_and_suggests_from_it() {
        let mut e = PathEdit::new("/home".into());
        assert_eq!(e.wanted("/", "/x"), None, "nothing typed yet");
        e.text = "/home/m".into();
        e.typed();
        assert_eq!(e.wanted("/", "/x").as_deref(), Some("/home"));
        assert_eq!(e.wanted("/", "/x"), None, "asked already");
        assert!(e.suggestions("/", "/x").is_empty());
        e.set_names("/home".into(), vec!["me".into(), "mo".into(), "you".into()]);
        assert_eq!(e.suggestions("/", "/x"), ["me", "mo"]);
        e.take("/", "me");
        assert_eq!(e.text, "/home/me/");
        assert_eq!(e.wanted("/", "/x").as_deref(), Some("/home/me"));
    }
}
