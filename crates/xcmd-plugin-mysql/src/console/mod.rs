//! The SQL console: a shell the plugin runs itself (`shell_open`), on a
//! connection of its own, so temporary tables, variables and transactions
//! last until it closes. It looks and splits statements as the `mysql`
//! client does.
//!
//! Its database follows the panel (`shell_cd` runs `USE`), and the panel
//! follows it (`USE` typed there is reported as `shell_cwd`). The line
//! editor and result tables are the kit's (`xcmd_plugin_kit::sql`); when a
//! statement runs is in `split`.

pub mod split;

use std::collections::VecDeque;
use std::time::Instant;

use base64::Engine;
use tokio::sync::{mpsc, watch};
use xcmd_plugin_kit::sql::editor::{self, Edit, Editor, Key, Keys, Prompt};
use xcmd_plugin_kit::sql::table::{self, ResultSet, DIM, RED, RESET, YELLOW};
use xcmd_plugin_kit::sql::{typed_path, CsvOut, History, Term};
use xcmd_plugin_kit::{send, Failure, Job, Result};
use xcmd_protocol::{code, Request, Response};

use crate::catalog::{Event, Ran, Server, Session};
use crate::connection::{self, STORE};
use crate::paths::{quote, Place};
use split::{Ending, Statement};

/// Rows of a result shown at most (`[plugin.mysql] console_rows`).
const ROWS: usize = 500;

const HELP: &str = "\
A statement runs at its ; (or the delimiter DELIMITER set), at \\G (its rows shown one at a time)
or \\g, and always on F5 or Ctrl+E. A procedure's, function's, trigger's or event's BEGIN … END
runs at its END; without changing the delimiter. Shift+Enter starts a new line; ↑ and ↓ go
through the lines, then the history. Ctrl+C stops a running statement, or clears what was typed.
  source file.sql         runs a script (\\. too; a path from your home folder, or a full one)
  :on error exit|ignore   whether a script stops at its first error
  :out file.csv           writes the next result to a CSV file (:out alone: shown after all)
  \\x                      shows rows one by one, a line per column (again: as tables)
  exit                    closes the console (quit, \\q; an open transaction is rolled back)";

/// What statements sent back, being shown: the result set read so far, the
/// database and transaction, whether there were errors.
struct View {
    out: Term,
    set: Option<ResultSet>,
    limit: usize,
    vertical: bool,
    /// This statement's rows one at a time (`\G`).
    once: bool,
    width: usize,
    db: String,
    transaction: bool,
    /// The database changed (USE): where the panel goes.
    moved: bool,
    errors: bool,
    started: Instant,
    /// `:out`: the next result set to a file.
    csv: CsvOut,
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", table::group(n), if n == 1 { one } else { many })
}

impl View {
    fn seconds(&self) -> String {
        format!("({:.2} sec)", self.started.elapsed().as_secs_f64())
    }

    /// Shows the result set read so far.
    fn end_set(&mut self) {
        // Its rows went to a file (`:out`): what became of it.
        match self.csv.end() {
            Some(Ok(text)) => self.out.line(&format!("{DIM}{text}")),
            Some(Err(text)) => self.out.line(&format!("{RED}{text}")),
            None => {}
        }
        if let Some(set) = self.set.take() {
            table::render(&set, self.width, self.vertical || self.once, &mut self.out.buf);
        }
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Row(row) if self.csv.writing() => {
                if let Err(text) = self.csv.row(&row) {
                    self.out.line(&format!("{RED}{text}"));
                    self.csv.end();
                }
            }
            Event::Row(row) => {
                if let Some(set) = &mut self.set {
                    set.add(row, self.limit);
                }
            }
            Event::Columns(columns) => {
                self.end_set();
                match self.csv.begin(&columns) {
                    Ok(true) => {}
                    Ok(false) => self.set = Some(ResultSet::new(columns)),
                    Err(text) => {
                        self.out.line(&format!("{RED}{text}"));
                        self.set = Some(ResultSet::new(columns));
                    }
                }
            }
            Event::Set(n) => {
                self.end_set();
                let rows = if n == 0 { "Empty set".to_owned() } else { format!("{} in set", plural(n, "row", "rows")) };
                self.out.line(&format!("{DIM}{rows} {}", self.seconds()));
            }
            Event::Done { affected, info } => {
                self.end_set();
                self.out.line(&format!("{DIM}Query OK, {} affected {}", plural(affected, "row", "rows"), self.seconds()));
                if !info.is_empty() {
                    self.out.line(&format!("{DIM}{info}"));
                }
            }
            Event::Warning { level, code, message } => {
                self.end_set();
                let color = if level.eq_ignore_ascii_case("note") { DIM } else { YELLOW };
                self.out.line(&format!("{color}{level} (Code {code}): {message}"));
            }
            Event::Error { code, state, message } => {
                self.end_set();
                self.errors = true;
                let mut lines = message.lines();
                self.out.line(&format!("{RED}ERROR {code} ({state}): {}", lines.next().unwrap_or_default()));
                for text in lines {
                    self.out.line(&format!("{RED}{text}"));
                }
            }
            Event::Database(db) => {
                self.moved = self.db != db;
                self.db = db;
            }
            Event::Transaction(open) => self.transaction = open,
        }
    }
}

pub struct Console<'a, S: Server> {
    server: &'a S,
    job: Job,
    commands: mpsc::Receiver<Request>,
    conn: String,
    session: Option<S::Session>,
    view: View,
    editor: Editor,
    keys: Keys,
    /// Keys typed while a statement ran, for after it.
    typed: VecDeque<Key>,
    /// The panel's place, as last reported.
    cwd: String,
    delimiter: String,
    exit_on_error: bool,
    /// Closing with a transaction open was warned about.
    warned: bool,
    history: History,
}

/// Runs the console opened at `path`, `cols` wide, until it is closed.
pub async fn run<S: Server>(server: &S, mut job: Job, path: &str, cols: u16) -> Result<()> {
    let id = job.id;
    let place = Place::parse(path, None)?;
    let conn = place.conn().ok_or_else(|| Failure::new(code::UNSUPPORTED, "Open the console in a connection"))?;
    let (conn, saved) = connection::find(conn)?;
    let commands = job.commands.take().ok_or_else(|| Failure::new(code::UNSUPPORTED, "The console needs a shell session"))?;
    let limit = match STORE.setting("console_rows") {
        Ok(Some(toml::Value::Integer(n))) if n > 0 => n as usize,
        _ => ROWS,
    };
    let history = History::next_to_settings("mysql-history.txt");
    let width = usize::from(cols).max(20);
    let mut console = Console {
        server,
        job,
        commands,
        conn: conn.clone(),
        session: None,
        view: View {
            out: Term::new(id),
            set: None,
            limit,
            vertical: false,
            once: false,
            width,
            db: String::new(),
            transaction: false,
            moved: false,
            errors: false,
            started: Instant::now(),
            csv: CsvOut::default(),
        },
        editor: Editor::new(history.load(), width),
        keys: Keys::default(),
        typed: VecDeque::new(),
        cwd: place.path(),
        delimiter: ";".into(),
        exit_on_error: true,
        warned: false,
        history,
    };
    console.view.out.buf.push_str(editor::MODES_ON);
    console.view.out.line(&format!("{DIM}MariaDB / MySQL console on {conn}. A statement runs at its ; (F5 always); :help for more."));
    console.view.out.flush();
    console.session = Some(console.server.session(&mut console.job, &conn).await?);
    // In the panel's database, or the connection's.
    let db = place.database().map(str::to_owned).or_else(|| (!saved.database.is_empty()).then(|| saved.database.clone()));
    if let Some(db) = db {
        console.quiet(&format!("USE {}", quote(&db))).await?;
    }
    console.view.moved = false;
    let result = console.repl().await;
    console.view.out.buf.push_str(editor::MODES_OFF);
    console.view.out.flush();
    result
}

impl<S: Server> Console<'_, S> {
    fn prompt(&self) -> Prompt {
        let db = if self.view.db.is_empty() { String::new() } else { format!("/{}", self.view.db) };
        let place = format!("{}{db}{}", self.conn, if self.view.transaction { "*" } else { "" });
        let color = if self.view.transaction { YELLOW } else { "\x1b[36m" };
        let width = place.chars().count() + 2;
        let more = match split::ending(&self.editor.text(), false, &self.delimiter) {
            Ending::More { open } => open.marker(),
            _ => "->",
        };
        Prompt { first: format!("{color}{place}{RESET}> "), more: format!("{DIM}{more:>w$}{RESET} ", w = width - 1), width }
    }

    fn draw(&mut self) {
        let prompt = self.prompt();
        self.editor.draw(&prompt, &mut self.view.out.buf);
    }

    /// Runs `sql` without showing what it sends back (but its errors).
    async fn quiet(&mut self, sql: &str) -> Result<Vec<Event>> {
        let Some(session) = &mut self.session else { return Ok(Vec::new()) };
        let (tx, mut rx) = mpsc::channel(1024);
        let (_stop, mut stop) = watch::channel(false);
        session.run(sql, &tx, &mut stop).await?;
        drop(tx);
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            match event {
                Event::Error { .. } => self.view.event(event),
                Event::Database(_) | Event::Transaction(_) => {
                    self.view.event(event.clone());
                    events.push(event);
                }
                event => events.push(event),
            }
        }
        self.view.out.flush();
        Ok(events)
    }

    /// Reports where the panel should be.
    fn report(&mut self) {
        if std::mem::take(&mut self.view.moved) {
            self.cwd = if self.view.db.is_empty() {
                Place::Server { conn: self.conn.clone() }.path()
            } else {
                Place::Database { conn: self.conn.clone(), db: self.view.db.clone() }.path()
            };
        }
        send(Response::ShellCwd { id: self.view.out.id, path: self.cwd.clone() });
    }

    async fn repl(&mut self) -> Result<()> {
        self.editor.clear();
        self.draw();
        self.view.out.flush();
        self.report();
        loop {
            let key = match self.typed.pop_front() {
                Some(key) => key,
                None => {
                    let request = tokio::select! {
                        request = self.commands.recv() => request,
                        _ = self.job.cancelled() => return Err(Failure::cancelled()),
                    };
                    match request {
                        None => return Ok(()),
                        Some(Request::ShellInput { data, .. }) => {
                            let bytes = base64::engine::general_purpose::STANDARD.decode(data).unwrap_or_default();
                            self.typed.extend(self.keys.feed(&bytes));
                        }
                        Some(Request::ShellResize { cols, .. }) => {
                            let prompt = self.prompt();
                            self.view.width = usize::from(cols).max(20);
                            self.editor.resize(self.view.width, &prompt);
                            self.draw();
                            self.view.out.flush();
                        }
                        Some(Request::ShellCd { path, .. }) => self.cd(&path).await?,
                        Some(_) => {}
                    }
                    continue;
                }
            };
            match self.editor.key(key) {
                Edit::None => {}
                Edit::Changed => self.draw(),
                Edit::ClearScreen => {
                    self.view.out.buf.push_str("\x1b[2J\x1b[H");
                    self.editor.clear_drawn();
                    self.draw();
                }
                Edit::Interrupt => {
                    let prompt = self.prompt();
                    self.editor.leave(&prompt, &mut self.view.out.buf);
                    self.editor.clear();
                    self.draw();
                    self.report();
                }
                Edit::Exit => {
                    if self.close() {
                        return Ok(());
                    }
                }
                Edit::Submit { force } => {
                    if self.submit(force).await? {
                        return Ok(());
                    }
                }
            }
            if self.typed.is_empty() {
                self.view.out.flush();
            }
        }
    }

    /// Whether to close now: not with a transaction open, the first time.
    fn close(&mut self) -> bool {
        let prompt = self.prompt();
        self.editor.leave(&prompt, &mut self.view.out.buf);
        if self.view.transaction && !self.warned {
            self.warned = true;
            self.view.out.line(&format!("{YELLOW}A transaction is open: closing rolls it back. Type exit again to close anyway."));
            self.editor.clear();
            self.draw();
            return false;
        }
        true
    }

    /// The panel moved to `path`: the console goes to its database.
    async fn cd(&mut self, path: &str) -> Result<()> {
        let place = match Place::parse(path, None) {
            Ok(place) if place.conn().is_some_and(|c| c.eq_ignore_ascii_case(&self.conn)) => place,
            // Elsewhere: stays where it is.
            _ => {
                self.report();
                return Ok(());
            }
        };
        if let Some(db) = place.database().filter(|db| *db != self.view.db).map(str::to_owned) {
            let prompt = self.prompt();
            let before = self.view.out.buf.len();
            self.quiet(&format!("USE {}", quote(&db))).await?;
            // An error was shown: under the input, which is drawn again.
            if self.view.out.buf.len() > before {
                let shown = self.view.out.buf.split_off(before);
                self.editor.leave(&prompt, &mut self.view.out.buf);
                self.view.out.buf.push_str(&shown);
                self.editor.clear_drawn();
            }
        }
        self.view.moved = false;
        self.cwd = place.path();
        self.draw();
        self.view.out.flush();
        self.report();
        Ok(())
    }

    /// Enter (or Ctrl+Enter) on the input: a console command, statements
    /// to run, or a new line. True: the console closes.
    async fn submit(&mut self, force: bool) -> Result<bool> {
        let text = self.editor.text();
        let command = text.trim();
        let single = !command.contains('\n');
        let lower = command.to_ascii_lowercase();
        let exit = matches!(lower.trim_end_matches(';'), "exit" | "quit" | "\\q");
        let is_command = command.starts_with(':')
            || lower == "\\x"
            || lower.starts_with("\\. ")
            || lower == "source"
            || lower.starts_with("source ")
            || exit;
        if single && is_command {
            self.remember(command);
            if exit {
                return Ok(self.close());
            }
            let prompt = self.prompt();
            self.editor.leave(&prompt, &mut self.view.out.buf);
            self.command(command).await?;
            self.next_prompt("");
            return Ok(false);
        }
        match split::ending(&text, force, &self.delimiter) {
            Ending::More { .. } => {
                self.editor.key(Key::ShiftEnter);
                self.draw();
            }
            Ending::Run { statements, rest, delimiter } => {
                let prompt = self.prompt();
                self.editor.leave(&prompt, &mut self.view.out.buf);
                let ran = text.strip_suffix(&rest).unwrap_or(&text).trim_end();
                self.remember(ran);
                self.delimiter = delimiter;
                self.run_all(&statements, false).await?;
                self.next_prompt(rest.trim_start_matches(['\r', '\n']));
            }
        }
        Ok(false)
    }

    fn next_prompt(&mut self, rest: &str) {
        self.editor.clear();
        self.editor.set_text(rest);
        self.draw();
        self.view.out.flush();
        self.report();
    }

    fn remember(&mut self, entry: &str) {
        self.editor.remember(entry);
        self.history.append(entry);
    }

    async fn command(&mut self, command: &str) -> Result<()> {
        let (name, arg) = command.split_once(char::is_whitespace).map_or((command, ""), |(n, a)| (n, a.trim()));
        match name.to_ascii_lowercase().as_str() {
            ":help" | ":h" | ":?" => {
                for line in HELP.lines() {
                    self.view.out.line(line);
                }
            }
            "\\x" => {
                self.view.vertical = !self.view.vertical;
                let how = if self.view.vertical { "one by one, a line per column" } else { "as tables" };
                self.view.out.line(&format!("{DIM}Rows are shown {how}."));
            }
            ":on" => match arg.to_ascii_lowercase().split_whitespace().collect::<Vec<_>>().as_slice() {
                ["error", "exit"] => self.exit_on_error = true,
                ["error", "ignore"] => self.exit_on_error = false,
                _ => self.view.out.line(&format!("{RED}Use :on error exit, or :on error ignore")),
            },
            ":out" => {
                let arg = arg.trim_end_matches(';').trim();
                if arg.is_empty() {
                    let was = self.view.csv.cancel();
                    self.view.out.line(&format!("{DIM}{}", if was { "The next result is shown, not written to a file." } else { "Use :out file.csv: the next result goes to that file" }));
                } else {
                    let path = typed_path(arg);
                    self.view.out.line(&format!("{DIM}The next result goes to {} (CSV).", path.display()));
                    self.view.csv.next_to(path);
                }
            }
            ":r" | "source" | "\\." => {
                let arg = arg.trim_end_matches(';').trim();
                let path = typed_path(arg);
                match std::fs::read(&path) {
                    Ok(bytes) if !arg.is_empty() => {
                        let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).into_owned();
                        let statements = split::script(&text);
                        self.view.out.line(&format!("{DIM}Running {} ({})…", path.display(), plural(statements.len() as u64, "statement", "statements")));
                        self.run_all(&statements, true).await?;
                    }
                    Ok(_) => self.view.out.line(&format!("{RED}Use source and a file")),
                    Err(e) => self.view.out.line(&format!("{RED}Can't read {}: {e}", path.display())),
                }
            }
            _ => self.view.out.line(&format!("{RED}There's no command {name}; :help lists them")),
        }
        Ok(())
    }

    /// Runs `statements` in turn; a script (`script`) stops at an error if
    /// `:on error exit`.
    async fn run_all(&mut self, statements: &[Statement], script: bool) -> Result<()> {
        for statement in statements {
            self.view.errors = false;
            self.view.once = statement.vertical;
            let go_on = self.run_statement(&statement.sql).await?;
            self.view.once = false;
            if !go_on || (script && self.exit_on_error && self.view.errors) {
                if script && self.view.errors {
                    self.view.out.line(&format!("{YELLOW}The script stopped at its error, line {} (:on error ignore goes on).", statement.line + 1));
                }
                return Ok(());
            }
        }
        Ok(())
    }

    /// Runs one statement, showing what it sends back as it comes; Ctrl+C
    /// stops it. False: it was stopped, or the connection failed.
    async fn run_statement(&mut self, sql: &str) -> Result<bool> {
        if self.session.is_none() {
            self.view.out.line(&format!("{DIM}Connecting again…"));
            self.view.out.flush();
            match self.server.session(&mut self.job, &self.conn).await {
                Ok(session) => self.session = Some(session),
                Err(e) if e.code == code::CANCELLED => return Err(e),
                Err(e) => {
                    self.view.out.line(&format!("{RED}{}", e.message));
                    return Ok(false);
                }
            }
            let db = self.view.db.clone();
            if !db.is_empty() {
                self.quiet(&format!("USE {}", quote(&db))).await?;
            }
        }
        let Some(session) = &mut self.session else { return Ok(false) };
        self.view.started = Instant::now();
        let (tx, mut rx) = mpsc::channel(256);
        let (stop_tx, mut stop) = watch::channel(false);
        let result = {
            let run = session.run(sql, &tx, &mut stop);
            tokio::pin!(run);
            loop {
                tokio::select! {
                    result = &mut run => break result,
                    Some(event) = rx.recv() => {
                        self.view.event(event);
                        if self.view.out.buf.len() > 4096 {
                            self.view.out.flush();
                        }
                    }
                    request = self.commands.recv() => match request {
                        // Closed: the statement is stopped with it.
                        None => break Ok(Ran::Stopped),
                        Some(Request::ShellInput { data, .. }) => {
                            let bytes = base64::engine::general_purpose::STANDARD.decode(data).unwrap_or_default();
                            for key in self.keys.feed(&bytes) {
                                if key == Key::Ctrl('c') {
                                    let _ = stop_tx.send(true);
                                } else {
                                    self.typed.push_back(key);
                                }
                            }
                        }
                        Some(Request::ShellResize { cols, .. }) => self.view.width = usize::from(cols).max(20),
                        Some(_) => {}
                    },
                    _ = self.job.cancelled() => return Err(Failure::cancelled()),
                }
            }
        };
        drop(tx);
        while let Ok(event) = rx.try_recv() {
            self.view.event(event);
        }
        self.view.end_set();
        let go_on = match result {
            Ok(Ran::Done) => true,
            Ok(Ran::Stopped) => {
                self.view.out.line(&format!("{YELLOW}Stopped after {:.2} sec.", self.view.started.elapsed().as_secs_f64()));
                false
            }
            Err(e) => {
                self.session = None;
                self.view.transaction = false;
                self.view.out.line(&format!("{RED}The connection failed: {}", e.message));
                self.view.out.line(&format!("{DIM}The next statement connects again; temporary tables, variables and an open transaction are gone."));
                false
            }
        };
        self.view.out.flush();
        Ok(go_on)
    }
}
