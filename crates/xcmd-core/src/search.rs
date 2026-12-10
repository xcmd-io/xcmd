//! Finding items by typing: quick search (the cursor jumps to a match) and
//! the panel filter (only matching items are shown). Both read what is
//! typed the same way, as a [`Query`].
//!
//! Text is compared *folded*: lower-case and without diacritics, so `zl`
//! finds `Žltý.txt` and `cafe` finds `Café`. Folding covers the Latin
//! letters of Western and Central European languages; other characters
//! are only lower-cased. A regular expression is compared as it is.

use regex::{Regex, RegexBuilder};

use crate::listing::split_ext;
use crate::select::wildcard;

/// `s` lower-cased and without diacritics (`Žltý Kôň` → `zlty kon`).
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii() {
            out.push(c.to_ascii_lowercase());
            continue;
        }
        for l in c.to_lowercase() {
            match base_letter(l) {
                Some(b) => out.push_str(b),
                // Combining marks (a name in decomposed form, as macOS
                // may store it) are dropped like the diacritics they are.
                None if ('\u{300}'..='\u{36f}').contains(&l) => {}
                None => out.push(l),
            }
        }
    }
    out
}

/// The plain letters for a lower-case Latin letter with a diacritic (or a
/// ligature), from Latin-1 Supplement and Latin Extended-A.
fn base_letter(c: char) -> Option<&'static str> {
    Some(match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => "a",
        'æ' => "ae",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' | 'ð' => "d",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'ĥ' | 'ħ' => "h",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'ĳ' => "ij",
        'ĵ' => "j",
        'ķ' | 'ĸ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ŉ' | 'ŋ' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'œ' => "oe",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ſ' => "s",
        'ß' => "ss",
        'ţ' | 'ť' | 'ŧ' => "t",
        'þ' => "th",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        _ => return None,
    })
}

/// Compiles a regular expression the way `/` takes it, as `less -i` does:
/// letter case is ignored unless the pattern has a capital letter (other
/// than in an escape such as `\D`). Err with the reason if it's not valid.
pub fn compile_regex(pattern: &str) -> Result<Regex, String> {
    let mut capital = false;
    let mut escaped = false;
    for c in pattern.chars() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c.is_uppercase() {
            capital = true;
        }
    }
    RegexBuilder::new(pattern).case_insensitive(!capital).build().map_err(|e| e.to_string())
}

/// What was typed into the search box, to search or to filter with.
/// Searching and filtering read it the same way:
///
/// * starting with `/`: a regular expression, anywhere in the name;
/// * otherwise text, ignoring case and diacritics: plain text matches
///   from the start of the name (`rep` finds `report.pdf`); with `*` (any
///   characters) or `?` (one character) in it, a pattern for the whole
///   name, as everywhere else (`*.cs` finds `a.cs`, not `a.csproj`; `*.`
///   finds names without an extension). Quick search, which jumps as the
///   pattern is typed, matches a pattern's start too (see
///   [`Query::typing`]). `;` separates several (`*.jpg; *.png`); a `/` at
///   the end means folders only (`build/`);
/// * after a `|`, names to leave out, read the same way (plain text from
///   the start, patterns whole, `/` at the end for folders), separated by
///   spaces or `;`:
///   `*.rs | target/ .git`. Nothing before the `|` means every name but
///   those. After a regular expression the `|` needs a space on each side
///   (` | `), since `|` belongs to the expression's syntax.
///
/// Find files reads its Names field the same way, and doesn't search the
/// folders left out.
#[derive(Debug, Clone)]
pub struct Query {
    /// As typed (two queries are the same if this is).
    text: String,
    how: QueryHow,
    /// Left out (after the `|`).
    exclude: Vec<Name>,
    /// Patterns match the start of a name too (quick search, as it is typed).
    typing: bool,
}

#[derive(Debug, Clone)]
enum QueryHow {
    /// Every name (nothing before the `|`).
    All,
    /// Any of these.
    Names(Vec<Name>),
    /// A regular expression, anywhere in the name.
    Regex(Regex),
}

/// One of the names looked for (separated by `;`) or left out (after the
/// `|`): ended with `/` (or `\`), it is a folder's.
#[derive(Debug, Clone)]
struct Name {
    part: NamePart,
    folders_only: bool,
}

impl Name {
    fn new(text: &str) -> Name {
        match text.strip_suffix(['/', '\\']) {
            Some(body) => Name { part: NamePart::new(body), folders_only: true },
            None => Name { part: NamePart::new(text), folders_only: false },
        }
    }

    /// Does the (folded) name of an item (a folder if `is_dir`) match?
    fn matches(&self, folded: &str, is_dir: bool, typing: bool) -> bool {
        (is_dir || !self.folders_only) && self.part.matches(folded, typing)
    }
}

#[derive(Debug, Clone)]
enum NamePart {
    /// Folded text: the name starts with it.
    Plain(String),
    /// Folded, with `*` or `?`: matches the whole name (or, `typing`, its
    /// start, as if `*` were added at the end).
    Wild(String),
}

impl NamePart {
    /// Folded text: a name's part, as typed.
    fn new(p: &str) -> NamePart {
        if p.contains(['*', '?']) { NamePart::Wild(fold(p)) } else { NamePart::Plain(fold(p)) }
    }

    /// Does the (folded) name match? `typing`: a pattern matches its
    /// start too.
    fn matches(&self, folded: &str, typing: bool) -> bool {
        match self {
            NamePart::Plain(text) => folded.starts_with(text.as_str()),
            NamePart::Wild(pattern) if typing => wildcard(format!("{pattern}*").as_bytes(), folded.as_bytes()),
            NamePart::Wild(pattern) => match pattern.strip_suffix('.') {
                // `*.`: names without an extension (`Makefile`), as in
                // Total Commander.
                Some(stem) if !stem.is_empty() => split_ext(folded, false).1.is_empty() && wildcard(stem.as_bytes(), folded.as_bytes()),
                _ => wildcard(pattern.as_bytes(), folded.as_bytes()),
            },
        }
    }
}

/// The part before the `|` and the part after it (if there is one).
fn split_excludes(text: &str) -> (&str, Option<&str>) {
    if let Some(i) = text.find(" | ") {
        return (&text[..i], Some(&text[i + 3..]));
    }
    if text.starts_with('/') {
        return (text, None); // a `|` without spaces belongs to the expression
    }
    match text.find('|') {
        Some(i) => (&text[..i], Some(&text[i + 1..])),
        None => (text, None),
    }
}

/// The names after the `|`.
fn parse_excludes(text: &str) -> Vec<Name> {
    text.split(|c: char| c == ';' || c.is_whitespace())
        .filter(|p| !p.is_empty())
        .map(Name::new)
        .collect()
}

impl PartialEq for Query {
    fn eq(&self, other: &Query) -> bool {
        self.text == other.text
    }
}

impl Eq for Query {}

impl Query {
    /// What was typed, read as above. `Ok(None)` when there is nothing to
    /// look for yet (no text, or just the `/`), Err with the reason for a
    /// regular expression that isn't valid.
    pub fn parse(text: &str) -> Result<Option<Query>, String> {
        let (include, exclude) = split_excludes(text);
        let query = match include.strip_prefix('/') {
            Some(pattern) => Query::regex(pattern)?,
            // Before a `|`, the space typed to separate it isn't part of a name.
            None if exclude.is_some() => Query::new(include.trim()),
            None => Query::new(include),
        };
        let Some(exclude) = exclude.map(parse_excludes) else { return Ok(query) };
        if exclude.is_empty() && query.is_none() {
            return Ok(None);
        }
        let mut query = query.unwrap_or(Query { text: String::new(), how: QueryHow::All, exclude: Vec::new(), typing: false });
        query.text = text.to_owned();
        query.exclude = exclude;
        Ok(Some(query))
    }

    /// Text (not a regular expression, even if it starts with `/`). None
    /// for no text.
    pub fn new(text: &str) -> Option<Query> {
        // Several, separated by `;`, are trimmed; a single one is taken as
        // typed (a name can start with a space). Each that ends with `/`
        // is a folder's (`/` alone: every folder).
        let parts: Vec<&str> = if text.contains(';') {
            text.split(';').map(str::trim).filter(|p| !p.is_empty()).collect()
        } else if text.is_empty() {
            Vec::new()
        } else {
            vec![text]
        };
        if parts.is_empty() {
            return None;
        }
        let parts = parts.into_iter().map(Name::new).collect();
        Some(Query { text: text.to_owned(), how: QueryHow::Names(parts), exclude: Vec::new(), typing: false })
    }

    /// A regular expression (see [`compile_regex`]). `Ok(None)` for an
    /// empty one, Err with the reason for an invalid one.
    pub fn regex(pattern: &str) -> Result<Option<Query>, String> {
        if pattern.is_empty() {
            return Ok(None);
        }
        let re = compile_regex(pattern)?;
        Ok(Some(Query { text: format!("/{pattern}"), how: QueryHow::Regex(re), exclude: Vec::new(), typing: false }))
    }

    /// For quick search, which jumps as it is typed: a pattern matches the
    /// start of a name too (`*.c` on the way to `*.cs` finds `a.cs`).
    pub fn typing(mut self) -> Query {
        self.typing = true;
        self
    }

    /// Is it a regular expression?
    pub fn is_regex(&self) -> bool {
        matches!(self.how, QueryHow::Regex(_))
    }

    /// Does the item named `name` (the full name, with its extension; a
    /// folder if `is_dir`) match?
    pub fn matches(&self, name: &str, is_dir: bool) -> bool {
        let hit = match &self.how {
            QueryHow::All => true,
            QueryHow::Names(parts) => {
                let folded = fold(name);
                parts.iter().any(|p| p.matches(&folded, is_dir, self.typing))
            }
            QueryHow::Regex(re) => re.is_match(name),
        };
        hit && !self.excluded(name, is_dir)
    }

    /// Is the item named `name` (a folder if `is_dir`) left out by a name
    /// after the `|`? (Find files doesn't search such folders.)
    pub fn excluded(&self, name: &str, is_dir: bool) -> bool {
        if self.exclude.is_empty() {
            return false;
        }
        let folded = fold(name);
        self.exclude.iter().any(|e| e.matches(&folded, is_dir, self.typing))
    }

    /// The positions (in their order) of the items that match, given as
    /// (name, is it a folder).
    pub fn find<'a>(&self, items: impl IntoIterator<Item = (&'a str, bool)>) -> Vec<usize> {
        items.into_iter().enumerate().filter(|(_, (n, d))| self.matches(n, *d)).map(|(i, _)| i).collect()
    }
}

/// The panel filter: the items a [`Query`] matches stay visible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameFilter {
    query: Query,
}

impl NameFilter {
    /// What the user typed, read like the search box (see [`Query`]). None
    /// if it filters nothing: no text, or a regular expression that isn't
    /// valid (see [`NameFilter::error`]).
    pub fn parse(text: &str) -> Option<NameFilter> {
        Some(NameFilter { query: Query::parse(text).ok()?? })
    }

    /// Is the item named `name` (a folder if `is_dir`) shown?
    pub fn accepts(&self, name: &str, is_dir: bool) -> bool {
        self.query.matches(name, is_dir)
    }

    /// Why the filter text can't be used, if it can't: a regular
    /// expression that isn't valid.
    pub fn error(text: &str) -> Option<String> {
        Query::parse(text).err()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding() {
        assert_eq!(fold("Žltý Kôň"), "zlty kon");
        assert_eq!(fold("ČAJ.txt"), "caj.txt");
        assert_eq!(fold("Straße"), "strasse");
        assert_eq!(fold("Œuvre Ærø"), "oeuvre aero");
        assert_eq!(fold("Łódź"), "lodz");
        // Decomposed: "e" + combining acute.
        assert_eq!(fold("Cafe\u{301}"), "cafe");
        // Other scripts are only lower-cased.
        assert_eq!(fold("ПРИВЕТ 東京"), "привет 東京");
        assert_eq!(fold(""), "");
    }

    fn files<'a>(names: &'a [&'a str]) -> impl Iterator<Item = (&'a str, bool)> + 'a {
        names.iter().map(|n| (*n, false))
    }

    fn find(q: &str, names: &[&str]) -> Vec<usize> {
        Query::parse(q).unwrap().unwrap().find(files(names))
    }

    #[test]
    fn text_matches_the_start_of_the_name() {
        let names = ["Annual report.pdf", "report-07.pdf", "Report.docx", "notes.txt"];
        assert_eq!(find("rep", &names), [1, 2]);
        assert_eq!(find("REP", &names), [1, 2], "case is ignored");
        assert_eq!(find("port", &names), Vec::<usize>::new(), "not further in");
        assert_eq!(find("report.d", &names), [2]);
    }

    #[test]
    fn matches_the_full_name_and_ignores_diacritics() {
        let names = ["Žltý.txt", "zlato", "čaj.md", "my-notes.txt"];
        assert_eq!(find("zl", &names), [0, 1]);
        assert_eq!(find("žl", &names), [0, 1], "typed with the diacritic too");
        assert_eq!(find("caj.m", &names), [2], "the extension counts");
        assert_eq!(find("my-n", &names), [3], "a dash is just a character");
        assert_eq!(find("a ", &["a b", "ab"]), [0], "a single text is taken as typed");
        assert!(Query::parse("").unwrap().is_none());
    }

    #[test]
    fn wildcards_alternatives_and_folders() {
        let names = ["a.txt", "notes.TXT", "report.pdf", "ŽLTÝ.md", "x.txt.bak"];
        assert_eq!(find("*.txt", &names), [0, 1], "a pattern: the whole name");
        assert_eq!(find("*.txt*", &names), [0, 1, 4]);
        assert_eq!(find("r?port.pdf", &names), [2]);
        assert_eq!(find("r?p", &names), Vec::<usize>::new(), "not just its start");
        assert_eq!(find("?ltý.*", &names), [3], "folded: ž is z");
        assert_eq!(find("*p?f", &names), [2], "* finds it further in");
        assert_eq!(find("*.md; rep", &names), [2, 3], "either; plain text from the start");
        assert!(Query::parse(" ; ").unwrap().is_none(), "nothing to look for");

        let items = [("build", true), ("build.rs", false), ("src", true)];
        let q = Query::parse("b/").unwrap().unwrap();
        assert_eq!(q.find(items), [0], "ending with /: folders only");
        assert_eq!(Query::parse("\\").unwrap().unwrap().find(items), [0, 2], "every folder");
        // Only the name that ends with `/` is a folder's.
        let q = Query::parse("*.rs;src\\").unwrap().unwrap();
        assert_eq!(q.find(items), [1, 2], "files *.rs, and the folder src");
        assert_eq!(Query::parse("*.rs; \\").unwrap().unwrap().find(items), [0, 1, 2], "*.rs, and every folder");
        assert!(Query::parse("b/;").unwrap().unwrap().matches("build", true) && !Query::parse("b/;").unwrap().unwrap().matches("build.rs", false));
        assert!(Query::parse("a*").unwrap().unwrap() == Query::parse("a*").unwrap().unwrap());
        assert!(Query::parse("a*").unwrap().unwrap() != Query::parse("a?").unwrap().unwrap());
    }

    #[test]
    fn patterns_match_whole_names_except_while_typing() {
        let names = ["abc.cs", "abc.csproj", "Makefile", "x.tar.gz", ".bashrc"];
        assert_eq!(find("*.cs", &names), [0], "as Total Commander has it");
        assert_eq!(find("*.cs*", &names), [0, 1]);
        assert_eq!(find("*.", &names), [2, 4], "no extension");
        assert_eq!(find("m*.", &names), [2]);
        assert_eq!(find("*.gz", &names), [3]);
        let typing = |q: &str| Query::parse(q).unwrap().unwrap().typing().find(files(&names));
        assert_eq!(typing("*.c"), [0, 1], "quick search: the start, as it is typed");
        assert_eq!(typing("abc"), [0, 1]);
        let q = Query::parse("| *.bak").unwrap().unwrap();
        assert!(q.excluded("a.bak", false) && !q.excluded("a.bakup", false), "left out: the whole name too");
    }

    fn find_re(pattern: &str, names: &[&str]) -> Vec<usize> {
        Query::regex(pattern).unwrap().unwrap().find(files(names))
    }

    #[test]
    fn regular_expressions_with_smart_case() {
        let names = ["IMG_0001.jpg", "img_02.JPG", "notes.txt", "Report.pdf", "report-07.pdf"];
        assert_eq!(find_re(r"^img_\d+", &names), [0, 1], "lower case: case ignored");
        assert_eq!(find_re("IMG", &names), [0], "a capital: case matters");
        assert_eq!(find_re(r"\.(jpg|pdf)$", &names), [0, 1, 3, 4]);
        assert_eq!(find_re(r"\D{6}\.pdf", &names), [3], "\\D is not a capital letter");
        assert_eq!(find_re("o.t", &names), [3, 4], "anywhere in the name");
        assert!(Query::regex("").unwrap().is_none());
        assert!(Query::regex("(unclosed").is_err());
        assert!(Query::regex("[").is_err());
    }

    #[test]
    fn a_slash_makes_it_a_regular_expression() {
        assert!(Query::parse("/").unwrap().is_none(), "just the slash: nothing yet");
        assert!(!Query::parse("rep").unwrap().unwrap().is_regex());
        let q = Query::parse("/^r.p").unwrap().unwrap();
        assert!(q.is_regex());
        assert_eq!(q.find([("report", false), ("rip", true), ("trap", false)]), [0, 1]);
        assert!(Query::parse("/(").is_err());
        assert!(Query::parse("(").unwrap().is_some(), "text: a ( is just a character");
        assert_eq!(Query::parse("/ab").unwrap(), Query::regex("ab").unwrap());
    }

    #[test]
    fn names_after_a_bar_are_left_out() {
        let names = ["main.rs", "main.rs.bak", "mod.rs", "Makefile"];
        assert_eq!(find("m | *.bak", &names), [0, 2, 3]);
        assert_eq!(find("m|mod;Make", &names), [0, 1], "no spaces needed; ; separates too");
        assert_eq!(find("m | mod make", &names), [0, 1], "spaces separate them");
        assert_eq!(find("| *.bak", &names), [0, 2, 3], "nothing before the bar: every other name");
        assert_eq!(find("m |", &names), [0, 1, 2, 3], "nothing after it: nothing left out");
        assert!(Query::parse(" | ").unwrap().is_none());
        assert!(Query::parse("| .git").unwrap().unwrap().excluded(".github", true), "from the start, as always");

        let items = [("target", true), ("target.rs", false), ("src", true)];
        let q = Query::parse("| target/").unwrap().unwrap();
        assert_eq!(q.find(items), [1, 2], "ending with /: folders only");
        assert!(q.excluded("Target", true) && !q.excluded("target", false));
        assert!(!Query::parse("rep").unwrap().unwrap().excluded("rep", false));

        let q = Query::parse(r"/\.(rs|toml)$ | build").unwrap().unwrap();
        assert!(q.is_regex());
        assert_eq!(q.find(files(&["a.rs", "build.rs", "x.toml", "a.md"])), [0, 2]);
        assert_eq!(Query::parse("/a|b").unwrap().unwrap().find(files(&["b", "c"])), [0], "| belongs to the expression");
        assert!(Query::parse("/( | x").is_err());

        let f = NameFilter::parse("*.jpg | thumb").unwrap();
        assert!(f.accepts("a.jpg", false) && !f.accepts("thumb-1.jpg", false));
        assert_ne!(Query::parse("m |").unwrap(), Query::parse("m").unwrap(), "as typed");
    }

    #[test]
    fn the_filter_reads_text_like_the_search_box() {
        let f = NameFilter::parse("rep").unwrap();
        assert!(f.accepts("Report.pdf", false) && !f.accepts("Annual report.pdf", false), "from the start");
        assert!(NameFilter::parse("koň").unwrap().accepts("KON.jpg", false), "folded");

        let f = NameFilter::parse("*.jpg; *.png").unwrap();
        assert!(f.accepts("a.JPG", false) && f.accepts("b.png", false) && !f.accepts("c.gif", false));
        assert!(!f.accepts("photos", true), "folders are filtered too");
        let dirs = NameFilter::parse("build*/").unwrap();
        assert!(dirs.accepts("build-x", true) && !dirs.accepts("build.rs", false));

        let f = NameFilter::parse(r"/^\d{4}-").unwrap();
        assert!(f.accepts("2026-11 trip", true) && !f.accepts("trip 2026-11", false));
        assert_eq!(f, NameFilter::parse(r"/^\d{4}-").unwrap());
        assert_ne!(f, NameFilter::parse(r"/^\d{4}").unwrap());

        assert!(NameFilter::parse("").is_none());
        assert!(NameFilter::parse(" ; ").is_none(), "nothing to match: filters nothing");
        assert!(NameFilter::parse("/").is_none(), "nothing after the slash");
        assert!(NameFilter::parse("/(").is_none(), "not valid: filters nothing");
        assert!(NameFilter::error("/(").is_some());
        assert!(NameFilter::error("/a(b)").is_none() && NameFilter::error("(plain").is_none());
    }
}
