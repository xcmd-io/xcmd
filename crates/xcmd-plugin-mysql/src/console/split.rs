//! When what was typed runs, and as which statements: as the `mysql`
//! client splits them, at the delimiter (`;`, changed by a `DELIMITER`
//! line), or at `\G` (shown a row at a time) and `\g`; and always on
//! Ctrl+Enter or F5.
//!
//! With `;` as the delimiter, a `;` doesn't end a procedure's, function's,
//! trigger's or event's definition inside its `BEGIN … END` (nor MariaDB's
//! `BEGIN NOT ATOMIC … END`), so they can be typed without changing the
//! delimiter. Delimiters inside strings, `` `identifiers` `` and comments
//! (`#`, `-- `, `/* */`) don't count.

/// A statement to run: its text (without the delimiter), whether to show
/// its rows one at a time (`\G`), and the line of the input it starts at
/// (from 0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    pub sql: String,
    pub vertical: bool,
    pub line: usize,
}

/// Where the input ends: in code, or inside something unfinished, as the
/// prompt shows (`->`, `'>`, `">`, `` `> ``, `/*>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Open {
    Code,
    Str(char),
    Ident,
    Comment,
}

impl Open {
    pub fn marker(self) -> &'static str {
        match self {
            Open::Code => "->",
            Open::Str('"') => "\">",
            Open::Str(_) => "'>",
            Open::Ident => "`>",
            Open::Comment => "/*>",
        }
    }
}

/// What Enter does with the input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ending {
    /// Run these statements, with this delimiter from now on; `rest`
    /// (after the last delimiter, not finished yet) stays to be edited.
    Run { statements: Vec<Statement>, rest: String, delimiter: String },
    /// Wait for more.
    More { open: Open },
}

/// What a text splits into.
struct Split {
    statements: Vec<Statement>,
    rest: String,
    rest_line: usize,
    open: Open,
    delimiter: String,
}

/// What Enter (or with `force`, Ctrl+Enter) does with `text`, with the
/// delimiter in use.
pub fn ending(text: &str, force: bool, delimiter: &str) -> Ending {
    let mut split = split(text, delimiter);
    let empty = blank(&split.rest);
    if empty || force {
        if !empty {
            split.statements.push(Statement { sql: split.rest.trim().to_owned(), vertical: false, line: split.rest_line });
        }
        return Ending::Run { statements: split.statements, rest: String::new(), delimiter: split.delimiter };
    }
    if split.statements.is_empty() && split.delimiter == delimiter {
        return Ending::More { open: split.open };
    }
    Ending::Run { statements: split.statements, rest: split.rest, delimiter: split.delimiter }
}

/// A script's statements (`source file.sql`), the text after the last
/// delimiter too.
pub fn script(text: &str) -> Vec<Statement> {
    let mut split = split(text, ";");
    if !blank(&split.rest) {
        split.statements.push(Statement { sql: split.rest.trim().to_owned(), vertical: false, line: split.rest_line });
    }
    split.statements
}

/// Whether `text` holds nothing to run: white space and comments only.
fn blank(text: &str) -> bool {
    only_comments(text)
}

/// Whether `text` is white space and comments, nothing else.
fn only_comments(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '#' || line_comment(&chars, i) {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else {
            return false;
        }
    }
    true
}

/// `--` starts a comment only when white space (or the end) follows.
fn line_comment(chars: &[char], i: usize) -> bool {
    chars[i] == '-' && chars.get(i + 1) == Some(&'-') && chars.get(i + 2).is_none_or(|c| c.is_whitespace())
}

/// Whether a statement of these words (so far) is a stored program's
/// definition whose body is a `BEGIN … END` block, and how deep in blocks
/// it is: then a `;` doesn't end it while it is inside one.
fn in_block(words: &[String]) -> bool {
    let w = |i: usize| words.get(i).map(String::as_str).unwrap_or_default();
    let program = match w(0) {
        "CREATE" => words.iter().take_while(|w| *w != "BEGIN").any(|w| matches!(w.as_str(), "PROCEDURE" | "FUNCTION" | "TRIGGER" | "EVENT")),
        "BEGIN" => w(1) == "NOT" && w(2) == "ATOMIC",
        _ => false,
    };
    if !program {
        return false;
    }
    let mut depth: i32 = 0;
    for (i, word) in words.iter().enumerate() {
        match word.as_str() {
            "BEGIN" => depth += 1,
            // (Not the CASE of END CASE.)
            "CASE" if i == 0 || words[i - 1] != "END" => depth += 1,
            "END" if !matches!(w(i + 1), "IF" | "LOOP" | "WHILE" | "REPEAT") => depth -= 1,
            _ => {}
        }
    }
    depth > 0
}

/// A `DELIMITER` line's new delimiter.
fn delimiter_line(line: &str) -> Option<String> {
    let line = line.trim();
    let (word, rest) = line.split_once(char::is_whitespace)?;
    if !word.eq_ignore_ascii_case("delimiter") {
        return None;
    }
    let new = rest.split_whitespace().next()?;
    Some(new.to_owned())
}

/// Splits `text` at `delimiter` (and `\G`, `\g`), following `DELIMITER`
/// lines.
fn split(text: &str, delimiter: &str) -> Split {
    let mut delimiter: String = delimiter.to_owned();
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut start_line = 0usize;
    let mut open = Open::Code;
    let lines: Vec<&str> = text.split('\n').collect();
    for (n, raw) in lines.iter().enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        // A DELIMITER line, between statements.
        if open == Open::Code && blank_so_far(&current) {
            if let Some(new) = delimiter_line(line) {
                delimiter = new;
                current.clear();
                start_line = n + 1;
                continue;
            }
        }
        if blank_so_far(&current) {
            current.clear();
            start_line = n;
        }
        let chars: Vec<char> = line.chars().collect();
        let delim: Vec<char> = delimiter.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            let next = chars.get(i + 1).copied();
            match open {
                Open::Code => {
                    if c.is_alphanumeric() || c == '_' || c == '$' {
                        word.push(c);
                    } else if !word.is_empty() {
                        words.push(std::mem::take(&mut word).to_uppercase());
                    }
                    let ends = |at: usize| !delim.is_empty() && chars[at..].starts_with(&delim);
                    if ends(i) && !(delimiter == ";" && in_block(&words)) {
                        if !word.is_empty() {
                            words.push(std::mem::take(&mut word).to_uppercase());
                        }
                        push(&mut statements, &mut current, false, start_line);
                        words.clear();
                        i += delim.len();
                        start_line = n;
                        continue;
                    }
                    if c == '\\' && matches!(next, Some('G' | 'g')) {
                        push(&mut statements, &mut current, next == Some('G'), start_line);
                        words.clear();
                        word.clear();
                        i += 2;
                        start_line = n;
                        continue;
                    }
                    if c == '#' || line_comment(&chars, i) {
                        // To the end of the line.
                        current.extend(&chars[i..]);
                        break;
                    }
                    match (c, next) {
                        ('/', Some('*')) => {
                            open = Open::Comment;
                            current.push_str("/*");
                            i += 2;
                            continue;
                        }
                        ('\'' | '"', _) => open = Open::Str(c),
                        ('`', _) => open = Open::Ident,
                        _ => {}
                    }
                    current.push(c);
                }
                Open::Str(quote) => {
                    current.push(c);
                    if c == '\\' {
                        // An escaped character stays inside.
                        if let Some(n) = next {
                            current.push(n);
                            i += 1;
                        }
                    } else if c == quote {
                        if next == Some(quote) {
                            current.push(quote);
                            i += 1;
                        } else {
                            open = Open::Code;
                        }
                    }
                }
                Open::Ident => {
                    current.push(c);
                    if c == '`' {
                        if next == Some('`') {
                            current.push('`');
                            i += 1;
                        } else {
                            open = Open::Code;
                        }
                    }
                }
                Open::Comment => {
                    current.push(c);
                    if c == '*' && next == Some('/') {
                        current.push('/');
                        i += 1;
                        open = Open::Code;
                    }
                }
            }
            i += 1;
        }
        if open == Open::Code && !word.is_empty() {
            words.push(std::mem::take(&mut word).to_uppercase());
        }
        if n + 1 < lines.len() {
            current.push('\n');
        }
    }
    Split { statements, rest: current, rest_line: start_line, open, delimiter }
}

/// Nothing but white space so far.
fn blank_so_far(text: &str) -> bool {
    text.chars().all(char::is_whitespace)
}

fn push(statements: &mut Vec<Statement>, current: &mut String, vertical: bool, line: usize) {
    let sql = std::mem::take(current);
    let leading = sql.len() - sql.trim_start().len();
    let line = line + sql[..leading].matches('\n').count();
    if !only_comments(&sql) {
        statements.push(Statement { sql: sql.trim().to_owned(), vertical, line });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str) -> Vec<String> {
        match ending(text, false, ";") {
            Ending::Run { statements, .. } => statements.into_iter().map(|s| s.sql).collect(),
            Ending::More { .. } => panic!("waits for more: {text}"),
        }
    }

    fn waits(text: &str) -> Open {
        match ending(text, false, ";") {
            Ending::More { open } => open,
            other => panic!("runs: {other:?}"),
        }
    }

    #[test]
    fn statements_end_at_the_delimiter_outside_strings_and_comments() {
        assert_eq!(run("select 1;"), ["select 1"]);
        assert_eq!(run("select 1; select 'a;b';"), ["select 1", "select 'a;b'"]);
        assert_eq!(run("select \"x;\" , `a;``b`;"), ["select \"x;\" , `a;``b`"]);
        assert_eq!(run("select 'it\\'s;'; -- done;\n"), ["select 'it\\'s;'"]);
        assert_eq!(run("select 1 /* ; */ + 2 # ;\n;"), ["select 1 /* ; */ + 2 # ;"]);
        // `--` without a space after it is minus minus.
        assert_eq!(run("select 1--1;"), ["select 1--1"]);
        assert_eq!(waits("select 1"), Open::Code);
        assert_eq!(waits("select 'a;"), Open::Str('\''));
        assert_eq!(waits("select `a;"), Open::Ident);
        assert_eq!(waits("select /* a;"), Open::Comment);
        assert_eq!(waits("select 1 -- ;"), Open::Code);
    }

    #[test]
    fn what_follows_the_last_delimiter_stays_and_ctrl_enter_runs_it() {
        match ending("select 1;\nselect", false, ";") {
            Ending::Run { statements, rest, .. } => {
                assert_eq!(statements.len(), 1);
                assert_eq!(rest, "select");
            }
            other => panic!("{other:?}"),
        }
        match ending("select 2", true, ";") {
            Ending::Run { statements, .. } => assert_eq!(statements[0].sql, "select 2"),
            other => panic!("{other:?}"),
        }
        // Only comments left: nothing waits.
        assert_eq!(run("select 1; -- the end"), ["select 1"]);
    }

    #[test]
    fn backslash_g_ends_a_statement_shown_a_row_at_a_time() {
        match ending("select * from t\\G\nselect 2\\g", false, ";") {
            Ending::Run { statements, .. } => {
                assert_eq!(statements.iter().map(|s| (s.sql.as_str(), s.vertical)).collect::<Vec<_>>(), [("select * from t", true), ("select 2", false)]);
                assert_eq!(statements[1].line, 1);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn delimiter_lines_change_it_as_in_the_mysql_client() {
        let text = "DELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END//\nDELIMITER ;\nCALL p();";
        match ending(text, false, ";") {
            Ending::Run { statements, rest, delimiter } => {
                assert_eq!(statements.iter().map(|s| s.sql.as_str()).collect::<Vec<_>>(), ["CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END", "CALL p()"]);
                assert_eq!(statements[1].line, 3);
                assert!(rest.trim().is_empty());
                assert_eq!(delimiter, ";");
            }
            other => panic!("{other:?}"),
        }
        // Alone: the delimiter changes, nothing runs.
        assert_eq!(ending("delimiter $$", false, ";"), Ending::Run { statements: Vec::new(), rest: String::new(), delimiter: "$$".into() });
        match ending("select 1; select 2$$", false, "$$") {
            Ending::Run { statements, .. } => assert_eq!(statements[0].sql, "select 1; select 2"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn stored_programs_run_at_the_end_of_their_block() {
        let body = "CREATE DEFINER=`root`@`%` PROCEDURE p()\nBEGIN\n  IF 1 THEN SELECT 1; END IF;\n  CASE WHEN 1 THEN SELECT 2; END CASE;\n";
        assert_eq!(waits(body), Open::Code);
        assert_eq!(run(&format!("{body}END;")), [format!("{body}END")]);
        assert_eq!(run("CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW SET NEW.a = 1;"), ["CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW SET NEW.a = 1"]);
        assert_eq!(waits("BEGIN NOT ATOMIC\n  SELECT 1;"), Open::Code);
        // A transaction's BEGIN is no block.
        assert_eq!(run("BEGIN; UPDATE t SET a = 1;"), ["BEGIN", "UPDATE t SET a = 1"]);
        assert_eq!(run("CREATE TABLE b (a int); SELECT CASE WHEN 1 THEN 2 END;"), ["CREATE TABLE b (a int)", "SELECT CASE WHEN 1 THEN 2 END"]);
    }

    #[test]
    fn scripts_run_to_the_end() {
        let statements = script("-- dump\nCREATE TABLE a (b int);\n\nINSERT INTO a VALUES (1)");
        assert_eq!(statements.iter().map(|s| (s.sql.as_str(), s.line)).collect::<Vec<_>>(), [("-- dump\nCREATE TABLE a (b int)", 0), ("INSERT INTO a VALUES (1)", 3)]);
    }
}
