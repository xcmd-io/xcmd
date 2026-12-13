//! The SQL console: a shell the plugin runs itself (`shell_open`), on a
//! connection of its own, so temp tables, `SET` options and transactions
//! last until it closes.
//!
//! Its database follows the panel (`shell_cd` runs `USE`), and the panel
//! follows it (`USE` typed there is reported as `shell_cwd`). What it does
//! with input is in `editor`, when a batch runs in `split`, and how results
//! look in `table`.

pub mod editor;
pub mod split;
pub mod table;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Instant;

use base64::Engine;
use tokio::sync::{mpsc, watch};
use xcmd_plugin_kit::{send, Failure, Job, Result};
use xcmd_protocol::{code, Request, Response};

use crate::catalog::{Event, Ran, Server, Session};
use crate::connection::{self, STORE};
use crate::paths::{quote, Place};
use editor::{Edit, Editor, Key, Keys, Prompt};
use split::{Batch, Ending};
use table::{ResultSet, DIM, RED, RESET, YELLOW};

/// Rows of a result shown at most (`[plugin.mssql] console_rows`).
const ROWS: usize = 500;
/// History entries kept.
const HISTORY: usize = 500;

const HELP: &str = "\
A batch runs on a line holding only GO (GO 3: three times), on Enter after a trailing ;
(not inside BEGIN … END, nor in CREATE PROCEDURE, FUNCTION, TRIGGER or VIEW: those need GO),
and always on F5 or Ctrl+E, as in SSMS. Shift+Enter starts a new line; ↑ and ↓ go through
the lines, then the history. Ctrl+C stops a running batch, or clears what was typed.
  :r file.sql             runs a script (a path from your home folder, or a full one)
  :on error exit|ignore   whether a script stops at its first error
  \\x                      shows rows one by one, a line per column (again: as tables)
  exit                    closes the console (an open transaction is rolled back)";

/// Output to the terminal, sent in pieces the protocol allows.
struct Term {
    id: u64,
    buf: String,
}

impl Term {
    fn flush(&mut self) {
        let text = std::mem::take(&mut self.buf);
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let mut end = rest.len().min(8192);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            let data = base64::engine::general_purpose::STANDARD.encode(&rest.as_bytes()[..end]);
            send(Response::ShellData { id: self.id, data });
            rest = &rest[end..];
        }
    }

    fn line(&mut self, text: &str) {
        self.buf.push_str(text);
        self.buf.push_str(RESET);
        self.buf.push_str("\r\n");
    }
}

/// What batches sent back, being shown: the result set read so far, the
/// database and transaction, whether there were errors.
struct View {
    out: Term,
    set: Option<ResultSet>,
    limit: usize,
    vertical: bool,
    width: usize,
    db: String,
    transaction: bool,
    /// The database changed (USE): where the panel goes.
    moved: bool,
    errors: bool,
    /// The first line of the batch in what was typed (for errors' lines).
    line: usize,
}

impl View {
    /// Shows the result set read so far.
    fn end_set(&mut self) {
        if let Some(set) = self.set.take() {
            table::render(&set, self.width, self.vertical, &mut self.out.buf);
        }
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Row(row) => {
                if let Some(set) = &mut self.set {
                    set.add(row, self.limit);
                }
            }
            Event::Columns(columns) => {
                self.end_set();
                self.set = Some(ResultSet::new(columns));
            }
            Event::Count(n) => {
                self.end_set();
                let rows = if n == 1 { "row" } else { "rows" };
                self.out.line(&format!("{DIM}({} {rows} affected)", table::group(n)));
            }
            Event::Message(text) => {
                self.end_set();
                for line in text.lines() {
                    self.out.line(line);
                }
            }
            Event::Error { number, class, state, line, procedure, message } => {
                self.end_set();
                self.errors = true;
                let line = if procedure.is_empty() { line as usize + self.line } else { line as usize };
                let procedure = if procedure.is_empty() { String::new() } else { format!(", Procedure {procedure}") };
                self.out.line(&format!("{RED}Msg {number}, Level {class}, State {state}{procedure}, Line {line}"));
                for text in message.lines() {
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
    /// Keys typed while a batch ran, for after it.
    typed: VecDeque<Key>,
    /// The panel's place, as last reported.
    cwd: String,
    exit_on_error: bool,
    /// Closing with a transaction open was warned about.
    warned: bool,
    history: Option<PathBuf>,
}

/// Where the history is kept: next to the settings.
fn history_file() -> Option<PathBuf> {
    Some(xcmd_core::config::config_file()?.parent()?.join("mssql-history.txt"))
}

fn load_history(path: Option<&PathBuf>) -> Vec<String> {
    let Some(text) = path.and_then(|p| std::fs::read_to_string(p).ok()) else { return Vec::new() };
    let entries: Vec<String> = text.lines().filter_map(history_entry).collect();
    let keep = entries.len().saturating_sub(HISTORY);
    let entries = entries[keep..].to_vec();
    // Grown twice as long: written again, as long as kept.
    if keep > HISTORY {
        if let Some(path) = path {
            let _ = std::fs::write(path, entries.iter().map(|e| json_string(e) + "\n").collect::<String>());
        }
    }
    entries
}

/// `text` as a history line: a TOML string, its line breaks escaped.
fn json_string(text: &str) -> String {
    toml::Value::String(text.to_owned()).to_string()
}

/// A history line read back.
fn history_entry(line: &str) -> Option<String> {
    let table: toml::Table = toml::from_str(&format!("e = {line}")).ok()?;
    table.get("e")?.as_str().map(str::to_owned)
}

/// The database a place is in.
fn database_of(place: &Place) -> Option<&str> {
    match place {
        Place::Top | Place::Server { .. } => None,
        Place::Database { db, .. }
        | Place::Kind { db, .. }
        | Place::Object { db, .. }
        | Place::Script { db, .. }
        | Place::Part { db, .. }
        | Place::Member { db, .. } => Some(db),
    }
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
    let history = history_file();
    let width = usize::from(cols).max(20);
    let mut console = Console {
        server,
        job,
        commands,
        conn: conn.clone(),
        session: None,
        view: View {
            out: Term { id, buf: String::new() },
            set: None,
            limit,
            vertical: false,
            width,
            db: String::new(),
            transaction: false,
            moved: false,
            errors: false,
            line: 0,
        },
        editor: Editor::new(load_history(history.as_ref()), width),
        keys: Keys::default(),
        typed: VecDeque::new(),
        cwd: place.path(),
        exit_on_error: true,
        warned: false,
        history,
    };
    console.view.out.buf.push_str(editor::MODES_ON);
    console.view.out.line(&format!("{DIM}SQL Server console on {conn}. A GO line or a trailing ; runs a batch, F5 always; :help for more."));
    console.view.out.flush();
    console.session = Some(console.server.session(&mut console.job, &conn).await?);
    // In the panel's database, or the connection's.
    let db = database_of(&place).map(str::to_owned).or_else(|| (!saved.database.is_empty()).then(|| saved.database.clone()));
    if let Some(db) = db {
        console.quiet(&format!("USE {}", quote(&db))).await?;
    }
    let found = console.quiet("SELECT DB_NAME(), @@TRANCOUNT").await?;
    if let Some(Event::Row(row)) = found.iter().find(|e| matches!(e, Event::Row(_))) {
        console.view.db = row.first().cloned().flatten().unwrap_or_default();
        console.view.transaction = row.get(1).cloned().flatten().is_some_and(|n| n != "0");
    }
    console.view.moved = false;
    let result = console.repl().await;
    console.view.out.buf.push_str(editor::MODES_OFF);
    console.view.out.flush();
    result
}

impl<S: Server> Console<'_, S> {
    fn prompt(&self) -> Prompt {
        let place = format!("{}/{}{}", self.conn, self.view.db, if self.view.transaction { "*" } else { "" });
        let color = if self.view.transaction { YELLOW } else { "\x1b[36m" };
        let width = place.chars().count() + 2;
        let more = match split::ending(&self.editor.text(), false) {
            Ending::More { go_only: true } => "GO",
            _ => "…",
        };
        Prompt {
            first: format!("{color}{place}{RESET}> "),
            more: format!("{DIM}{more:>w$}{RESET}> ", w = width - 2),
            width,
        }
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
            self.cwd = Place::Database { conn: self.conn.clone(), db: self.view.db.clone() }.path();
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
                    // Drawn from the top now.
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
        if let Some(db) = database_of(&place).filter(|db| !db.eq_ignore_ascii_case(&self.view.db)).map(str::to_owned) {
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

    /// Enter (or Ctrl+Enter) on the input: a console command, batches to
    /// run, or a new line. True: the console closes.
    async fn submit(&mut self, force: bool) -> Result<bool> {
        let text = self.editor.text();
        let command = text.trim();
        let single = !command.contains('\n');
        if single && (command.starts_with(':') || command == "\\x" || command.eq_ignore_ascii_case("exit") || command.eq_ignore_ascii_case("quit")) {
            self.remember(command);
            if command.eq_ignore_ascii_case("exit") || command.eq_ignore_ascii_case("quit") {
                return Ok(self.close());
            }
            let prompt = self.prompt();
            self.editor.leave(&prompt, &mut self.view.out.buf);
            self.command(command).await?;
            self.next_prompt("");
            return Ok(false);
        }
        match split::ending(&text, force) {
            Ending::More { .. } => {
                self.editor.key(Key::ShiftEnter);
                self.draw();
            }
            Ending::Run { batches, rest } => {
                let prompt = self.prompt();
                self.editor.leave(&prompt, &mut self.view.out.buf);
                let ran = text.strip_suffix(&rest).unwrap_or(&text).trim_end();
                self.remember(ran);
                self.run_all(&batches, false).await?;
                self.next_prompt(&rest);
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
        if let Some(path) = &self.history {
            use std::io::Write;
            if !entry.trim().is_empty() {
                if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                    let _ = writeln!(file, "{}", json_string(entry));
                }
            }
        }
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
            ":r" => {
                let path = match arg.strip_prefix('~') {
                    Some(rest) => home().join(rest.trim_start_matches(['/', '\\'])),
                    None => home().join(arg),
                };
                match std::fs::read(&path) {
                    Ok(bytes) if !arg.is_empty() => {
                        let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).into_owned();
                        let batches = split::script(&text);
                        self.view.out.line(&format!("{DIM}Running {} ({} batches)…", path.display(), batches.len()));
                        self.run_all(&batches, true).await?;
                    }
                    Ok(_) => self.view.out.line(&format!("{RED}Use :r and a file")),
                    Err(e) => self.view.out.line(&format!("{RED}Can't read {}: {e}", path.display())),
                }
            }
            _ => self.view.out.line(&format!("{RED}There's no command {name}; :help lists them")),
        }
        Ok(())
    }

    /// Runs `batches` in turn; a script (`script`) stops at an error if
    /// `:on error exit`.
    async fn run_all(&mut self, batches: &[Batch], script: bool) -> Result<()> {
        for batch in batches {
            for _ in 0..batch.times {
                self.view.errors = false;
                self.view.line = batch.line;
                let go_on = self.run_batch(&batch.sql).await?;
                if !go_on || (script && self.exit_on_error && self.view.errors) {
                    if script && self.view.errors {
                        self.view.out.line(&format!("{YELLOW}The script stopped at its error (:on error ignore goes on)."));
                    }
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Runs one batch, showing what it sends back as it comes; Ctrl+C stops
    /// it. False: it was stopped, or the connection failed.
    async fn run_batch(&mut self, sql: &str) -> Result<bool> {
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
        let started = Instant::now();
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
                        // Closed: the batch is cancelled with it.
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
        let seconds = started.elapsed().as_secs_f64();
        let go_on = match result {
            Ok(Ran::Done) => {
                self.view.out.line(&format!("{DIM}Completed in {seconds:.2} s"));
                true
            }
            Ok(Ran::Stopped) => {
                self.view.out.line(&format!("{YELLOW}Cancelled after {seconds:.2} s."));
                false
            }
            Err(e) => {
                self.session = None;
                self.view.transaction = false;
                self.view.out.line(&format!("{RED}The connection failed: {}", e.message));
                self.view.out.line(&format!("{DIM}The next batch connects again; temp tables, SET options and an open transaction are gone."));
                false
            }
        };
        self.view.out.flush();
        Ok(go_on)
    }
}

fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default()
}
