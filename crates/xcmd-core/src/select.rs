//! Selecting items by pattern (`+` / `-` in a panel): `*.txt`, `report-??.pdf`,
//! several patterns separated by `;`.

/// A parsed selection pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    /// Lower-cased wildcard patterns, and whether each is a folder's (it
    /// ended with `/` or `\`; otherwise it matches files and folders
    /// alike). An item matches if any matches.
    parts: Vec<(String, bool)>,
}

impl Pattern {
    /// Parses what the user typed: `*.txt; *.md`, `build*/` (folders only),
    /// `*.*` (every name, with or without an extension). None if there is
    /// nothing to match.
    pub fn parse(text: &str) -> Option<Pattern> {
        let parts: Vec<(String, bool)> = text
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (p, folders_only) = match p.strip_suffix(['/', '\\']) {
                    Some(stem) => (stem, true),
                    None => (p, false),
                };
                // As in DOS and Total Commander, `*.*` means every name.
                let p = if p == "*.*" || p.is_empty() { "*" } else { p };
                (p.to_lowercase(), folders_only)
            })
            .collect();
        (!parts.is_empty()).then_some(Pattern { parts })
    }

    /// Does the item named `name` (a folder if `is_dir`) match?
    pub fn matches(&self, name: &str, is_dir: bool) -> bool {
        let name = name.to_lowercase();
        self.parts.iter().any(|(p, folders_only)| (is_dir || !folders_only) && wildcard(p.as_bytes(), name.as_bytes()))
    }
}

/// `*` matches any run of characters (also none), `?` exactly one; the rest
/// literally. Iterative, with backtracking to the last `*` only, so it is
/// linear-ish even for patterns like `*a*a*a*b`.
pub(crate) fn wildcard(p: &[u8], s: &[u8]) -> bool {
    // Work on chars, so `?` matches one character, not one UTF-8 byte.
    let p: Vec<char> = String::from_utf8_lossy(p).chars().collect();
    let s: Vec<char> = String::from_utf8_lossy(s).chars().collect();
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, si));
            pi += 1;
        } else if let Some((sp, ss)) = star {
            pi = sp + 1;
            si = ss + 1;
            star = Some((sp, ss + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pattern: &str, name: &str) -> bool {
        Pattern::parse(pattern).unwrap().matches(name, false)
    }

    #[test]
    fn wildcards() {
        assert!(m("*.txt", "a.txt") && m("*.TXT", "Notes.txt"));
        assert!(!m("*.txt", "a.txt.bak"));
        assert!(m("*", "anything") && m("*.*", "README") && m("*.*", "a.b"));
        assert!(m("report-??.pdf", "report-07.pdf") && !m("report-??.pdf", "report-7.pdf"));
        assert!(m("?aj.txt", "čaj.txt"), "? is one character, not one byte");
        assert!(m("*a*a*b", "aaaaaaaaab") && !m("*a*a*b", "aaaaaaaaaa"));
        assert!(m("*.txt; *.md", "x.md") && m("*.txt;*.md", "y.txt") && !m("*.txt;*.md", "z.rs"));
        assert!(m("exact", "Exact") && !m("exact", "exactly"));
    }

    #[test]
    fn files_and_folders() {
        let all = Pattern::parse("*.*").unwrap();
        assert!(all.matches("a.txt", false) && all.matches("src", true), "files and folders by default");
        assert!(Pattern::parse("t*").unwrap().matches("target", true));
        let dirs = Pattern::parse("t*/").unwrap();
        assert!(dirs.matches("target", true) && !dirs.matches("tests.rs", false));
        // Only the pattern that ends with `/` is a folder's.
        let both = Pattern::parse("*.rs; t*/").unwrap();
        assert!(both.matches("main.rs", false) && both.matches("target", true) && !both.matches("tests.txt", false));
        assert!(Pattern::parse("\\").unwrap().matches("any folder", true), "`\\` alone: all folders");
        assert!(Pattern::parse("  ; ").is_none());
    }
}
