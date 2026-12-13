//! When what was typed runs, and as which batches: on a line holding only
//! `GO [n]` (as in sqlcmd and SSMS), on Enter after a trailing `;`, or
//! always on Ctrl+Enter.
//!
//! A `;` doesn't run the batch inside a `BEGIN … END` block (`BEGIN TRAN`
//! is not a block) or a `CASE … END`, nor in a batch that creates or alters
//! a procedure, function, trigger or view: those run on `GO` or Ctrl+Enter.
//! `GO` and `;` inside strings, `[identifiers]`, `"identifiers"` and
//! comments don't count.

/// A batch to run: its text, how many times (`GO 3`), and the line of the
/// input it starts at (from 0), for errors' line numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    pub sql: String,
    pub times: u32,
    pub line: usize,
}

/// What Enter does with the input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ending {
    /// Run these batches; `rest` (after the last `GO`, not finished yet)
    /// stays to be edited.
    Run { batches: Vec<Batch>, rest: String },
    /// Wait for more: only a `GO` line (or Ctrl+Enter) runs it
    /// (`go_only`), or a `;` too.
    More { go_only: bool },
}

/// What Enter (or with `force`, Ctrl+Enter) does with `text`.
pub fn ending(text: &str, force: bool) -> Ending {
    let (mut batches, rest, rest_line) = split(text);
    if rest.trim().is_empty() {
        return Ending::Run { batches, rest: String::new() };
    }
    let (complete, go_only) = finished(&rest);
    if force || complete {
        batches.push(Batch { sql: rest, times: 1, line: rest_line });
        Ending::Run { batches, rest: String::new() }
    } else if !batches.is_empty() {
        Ending::Run { batches, rest }
    } else {
        Ending::More { go_only }
    }
}

/// A script's batches (`:r file.sql`): as split by `GO` lines, the text
/// after the last one too.
pub fn script(text: &str) -> Vec<Batch> {
    let (mut batches, rest, line) = split(text);
    if !rest.trim().is_empty() {
        batches.push(Batch { sql: rest, times: 1, line });
    }
    batches
}

/// Where the lexer is: in code, or inside something `GO` and `;` don't
/// count in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lex {
    Code,
    /// A string ('…', N'…').
    Str,
    /// A [bracketed] identifier.
    Bracket,
    /// A "quoted" identifier.
    Quoted,
    /// A -- comment, to the end of the line.
    Line,
    /// /* comments */, which nest in T-SQL.
    Block(u32),
}

/// What the lexer found in some text.
#[derive(Default)]
struct Scan {
    /// The words outside strings and comments, in upper case.
    words: Vec<String>,
    /// The last character outside comments that isn't white space.
    last: Option<char>,
}

/// Lexes `line` (without its newline) from state `lex`; the state at its
/// end. Words and the last character go to `scan`.
fn lex_line(line: &str, mut lex: Lex, scan: &mut Scan) -> Lex {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    let mut word = String::new();
    let end_word = |word: &mut String, scan: &mut Scan| {
        if !word.is_empty() {
            scan.words.push(std::mem::take(word).to_uppercase());
        }
    };
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match lex {
            Lex::Code => {
                if c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$') {
                    word.push(c);
                    scan.last = Some(c);
                    i += 1;
                    continue;
                }
                end_word(&mut word, scan);
                match (c, next) {
                    ('-', Some('-')) => {
                        lex = Lex::Line;
                        i += 1;
                    }
                    ('/', Some('*')) => {
                        lex = Lex::Block(1);
                        i += 1;
                    }
                    ('\'', _) => lex = Lex::Str,
                    ('[', _) => lex = Lex::Bracket,
                    ('"', _) => lex = Lex::Quoted,
                    _ => {}
                }
                if !matches!(lex, Lex::Line | Lex::Block(_)) && !c.is_whitespace() {
                    scan.last = Some(c);
                }
            }
            // A doubled quote stays inside.
            Lex::Str | Lex::Bracket | Lex::Quoted => {
                let close = match lex {
                    Lex::Str => '\'',
                    Lex::Bracket => ']',
                    _ => '"',
                };
                scan.last = Some(c);
                if c == close {
                    if next == Some(close) {
                        i += 1;
                    } else {
                        lex = Lex::Code;
                    }
                }
            }
            Lex::Line => {}
            Lex::Block(depth) => match (c, next) {
                ('*', Some('/')) => {
                    lex = if depth == 1 { Lex::Code } else { Lex::Block(depth - 1) };
                    i += 1;
                }
                ('/', Some('*')) => {
                    lex = Lex::Block(depth + 1);
                    i += 1;
                }
                _ => {}
            },
        }
        i += 1;
    }
    end_word(&mut word, scan);
    if lex == Lex::Line { Lex::Code } else { lex }
}

/// `n` if `line` (starting in code) is a `GO [n]` line, which may end in
/// a -- comment.
fn go_line(line: &str) -> Option<u32> {
    let code = line.split("--").next().unwrap_or_default();
    let mut words = code.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("go") {
        return None;
    }
    match (words.next(), words.next()) {
        (None, _) => Some(1),
        (Some(n), None) => n.parse().ok().filter(|&n| n > 0),
        _ => None,
    }
}

/// The batches ended by `GO` lines, and the text after the last one with
/// its first line.
fn split(text: &str) -> (Vec<Batch>, String, usize) {
    let mut batches = Vec::new();
    let mut lex = Lex::Code;
    let mut start = 0;
    let mut current: Vec<&str> = Vec::new();
    let lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    for (n, line) in lines.iter().enumerate() {
        if lex == Lex::Code {
            if let Some(times) = go_line(line) {
                let sql = current.join("\n");
                if !sql.trim().is_empty() {
                    batches.push(Batch { sql, times, line: start });
                }
                current.clear();
                start = n + 1;
                continue;
            }
        }
        lex = lex_line(line, lex, &mut Scan::default());
        current.push(line);
    }
    (batches, current.join("\n"), start)
}

/// Whether `sql` is finished by its trailing `;` (outside blocks, and not
/// a module's definition), and whether only `GO` can finish it.
fn finished(sql: &str) -> (bool, bool) {
    let mut scan = Scan::default();
    let mut lex = Lex::Code;
    for line in sql.split('\n') {
        lex = lex_line(line, lex, &mut scan);
    }
    let w = |i: usize| scan.words.get(i).map(String::as_str).unwrap_or_default();
    let is_module = |kind: &str| matches!(kind, "PROC" | "PROCEDURE" | "FUNCTION" | "TRIGGER" | "VIEW");
    let module = match w(0) {
        "CREATE" if w(1) == "OR" && w(2) == "ALTER" => is_module(w(3)),
        "CREATE" | "ALTER" => is_module(w(1)),
        _ => false,
    };
    let mut depth: u32 = 0;
    for (i, word) in scan.words.iter().enumerate() {
        match word.as_str() {
            "BEGIN" if !matches!(w(i + 1), "TRAN" | "TRANSACTION" | "DISTRIBUTED" | "DIALOG" | "CONVERSATION") => depth += 1,
            "CASE" => depth += 1,
            "END" if w(i + 1) != "CONVERSATION" => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let complete = lex == Lex::Code && scan.last == Some(';') && depth == 0 && !module;
    (complete, module)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str) -> Vec<(String, u32, usize)> {
        match ending(text, false) {
            Ending::Run { batches, rest } => {
                assert_eq!(rest, "", "{text:?}");
                batches.into_iter().map(|b| (b.sql, b.times, b.line)).collect()
            }
            more => panic!("{text:?}: {more:?}"),
        }
    }

    fn waits(text: &str) -> bool {
        match ending(text, false) {
            Ending::More { go_only } => go_only,
            run => panic!("{text:?} runs: {run:?}"),
        }
    }

    #[test]
    fn a_trailing_semicolon_or_a_go_line_runs_it() {
        assert_eq!(run("select 1;"), [("select 1;".to_owned(), 1, 0)]);
        assert_eq!(run("select 1; -- the first"), [("select 1; -- the first".to_owned(), 1, 0)]);
        assert_eq!(run("select 1\nfrom t\ngo"), [("select 1\nfrom t".to_owned(), 1, 0)]);
        assert_eq!(run("insert t default values\n  GO 3  -- thrice"), [("insert t default values".to_owned(), 3, 0)]);
        assert!(!waits("select 1"));
        assert!(!waits("select 1\nfrom t"));
        // Blank input, or only GO: nothing to run.
        assert_eq!(run(""), []);
        assert_eq!(run("go"), []);
    }

    #[test]
    fn go_and_semicolons_in_strings_comments_and_names_dont_count() {
        assert!(!waits("select 'a;"));
        assert!(!waits("select 'it''s;'"), "a doubled quote stays in the string");
        assert_eq!(run("select 'it''s';"), [("select 'it''s';".to_owned(), 1, 0)]);
        assert!(!waits("select 1 /* done; */"));
        assert!(!waits("select [a;]"));
        assert!(!waits("select 1 as \"x;\""));
        // GO inside a string or a comment that spans lines.
        assert!(!waits("select 'one\ngo"));
        assert!(!waits("/* a comment\ngo"));
        assert!(!waits("/* /* nested */\ngo"));
        assert_eq!(run("/* /* nested */ */\ngo"), [("/* /* nested */ */".to_owned(), 1, 0)]);
        // A word starting with go isn't GO.
        assert!(!waits("goto here"));
    }

    #[test]
    fn blocks_and_module_definitions_wait_for_go() {
        assert!(!waits("if 1 = 1\nbegin\n  select 1;"));
        assert_eq!(run("if 1 = 1\nbegin\n  select 1;\nend;").len(), 1);
        assert_eq!(run("begin tran;").len(), 1, "BEGIN TRAN is no block");
        assert_eq!(run("begin transaction t1;").len(), 1);
        assert!(!waits("begin try\n  select 1/0;\nend try\nbegin catch\n  select 2;"));
        assert_eq!(run("begin try\n  select 1/0;\nend try\nbegin catch\n  select 2;\nend catch;").len(), 1);
        assert!(!waits("select case when 1 = 1 then 'a;'"));
        assert_eq!(run("select case x when 1 then 'a' end;").len(), 1);
        assert!(waits("create procedure p as\nselect 1;"));
        assert!(waits("CREATE OR ALTER VIEW v AS SELECT 1 AS a;"));
        assert!(waits("-- a note\nalter function f() returns int as begin return 1; end;"));
        assert!(!waits("create table t (a int)"));
        assert_eq!(run("create table t (a int);").len(), 1);
        assert_eq!(run("create procedure p as\nselect 1;\ngo"), [("create procedure p as\nselect 1;".to_owned(), 1, 0)]);
    }

    #[test]
    fn batches_before_the_last_go_run_and_the_rest_stays() {
        let pasted = "select 1\ngo\n\nselect 2\nGO 2\nselect 3";
        let Ending::Run { batches, rest } = ending(pasted, false) else { panic!() };
        assert_eq!(batches.iter().map(|b| (b.sql.as_str(), b.times, b.line)).collect::<Vec<_>>(), [("select 1", 1, 0), ("\nselect 2", 2, 2)]);
        assert_eq!(rest, "select 3");
        // Ctrl+Enter: the rest too.
        let Ending::Run { batches, rest } = ending(pasted, true) else { panic!() };
        assert_eq!((batches.len(), batches[2].line, rest.as_str()), (3, 5, ""));
        assert_eq!(ending("create procedure p as select 1", true), Ending::Run { batches: vec![Batch { sql: "create procedure p as select 1".into(), times: 1, line: 0 }], rest: String::new() });
    }

    #[test]
    fn a_script_is_split_by_its_go_lines() {
        let batches = script("use Sales\r\nGO\r\ncreate view v as select 1 as a;\r\ngo\r\nselect * from v\r\n");
        assert_eq!(batches.iter().map(|b| (b.sql.as_str(), b.line)).collect::<Vec<_>>(), [("use Sales", 0), ("create view v as select 1 as a;", 2), ("select * from v\n", 4)]);
    }
}
