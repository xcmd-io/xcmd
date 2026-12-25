//! The plugin's requests against a fake server, with saved connections in
//! a temporary settings file.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use xcmd_plugin_kit::{Failure, Job, Plugin, Result};
use xcmd_protocol::{code, Request, Response, RowValue, Value};

use crate::catalog::{Cell, ConsoleColumn, Event, Query, Ran, Rows, Server, Session};
use crate::catalog;
use crate::paths::{Kind, ObjName, Part, SCRIPT};
use crate::plugin::Mssql;

/// Answers each query (by its `Debug`) with set rows; records what was
/// asked, in which database.
#[derive(Default)]
struct Fake {
    answers: HashMap<String, Rows>,
    errors: HashMap<String, Failure>,
    asked: Mutex<Vec<(Option<String>, String)>>,
    /// What a stream sends, and the queries streamed.
    stream_rows: Rows,
    streamed: Arc<Mutex<Vec<String>>>,
    /// Rows sent by streams so far (how far the server got).
    sent: Arc<std::sync::atomic::AtomicUsize>,
    /// What the console's batches send back, by their text; the batches
    /// run.
    console: Arc<HashMap<String, Vec<Event>>>,
    ran: Arc<Mutex<Vec<String>>>,
}

/// The console's connection to the fake: answers batches as set; one
/// holding WAITFOR runs until stopped.
struct FakeSession {
    answers: Arc<HashMap<String, Vec<Event>>>,
    ran: Arc<Mutex<Vec<String>>>,
}

impl Session for FakeSession {
    async fn run(&mut self, sql: &str, events: &tokio::sync::mpsc::Sender<Event>, stop: &mut tokio::sync::watch::Receiver<bool>) -> Result<Ran> {
        self.ran.lock().unwrap().push(sql.to_owned());
        if sql.to_ascii_lowercase().contains("waitfor") {
            let _ = stop.wait_for(|&s| s).await;
            return Ok(Ran::Stopped);
        }
        let mut answer = self.answers.get(sql).cloned().unwrap_or_default();
        if let Some(db) = sql.strip_prefix("USE [").and_then(|s| s.strip_suffix(']')) {
            answer.push(Event::Database(db.to_owned()));
        }
        for event in answer {
            let _ = events.send(event).await;
        }
        Ok(Ran::Done)
    }
}

impl Fake {
    fn answer(mut self, query: Query, rows: Rows) -> Self {
        self.answers.insert(format!("{query:?}"), rows);
        self
    }

    fn fail(mut self, query: Query, failure: Failure) -> Self {
        self.errors.insert(format!("{query:?}"), failure);
        self
    }
}

impl Server for Fake {
    type Session = FakeSession;

    async fn session(&self, _job: &mut Job, conn: &str) -> Result<FakeSession> {
        assert_eq!(conn, "prod");
        Ok(FakeSession { answers: self.console.clone(), ran: self.ran.clone() })
    }

    async fn query(&self, _job: &mut Job, conn: &str, db: Option<&str>, query: &Query) -> Result<Rows> {
        assert_eq!(conn, "prod", "connections are named as saved");
        let key = format!("{query:?}");
        self.asked.lock().unwrap().push((db.map(str::to_owned), key.clone()));
        if let Some(failure) = self.errors.get(&key) {
            return Err(failure.clone());
        }
        self.answers.get(&key).cloned().ok_or_else(|| Failure::new("sql", format!("no answer for {key}")))
    }

    async fn stream(&self, _job: &mut Job, conn: &str, db: &str, sql: String) -> Result<crate::catalog::RowStream> {
        assert_eq!((conn, db), ("prod", "Sales"));
        self.streamed.lock().unwrap().push(sql);
        // As the real one: no more than its channel holds is read ahead.
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let rows = self.stream_rows.clone();
        let sent = self.sent.clone();
        tokio::spawn(async move {
            for row in rows {
                if tx.send(Ok(row)).await.is_err() {
                    return;
                }
                sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });
        Ok(rx)
    }

    async fn forget(&self, _conn: &str) {}
}

fn t(s: &str) -> Cell {
    Cell::Text(s.into())
}

const NO: Cell = Cell::Bool(false);

/// A settings folder with connection `prod` (and `Test`), used as the
/// settings while `f` runs; the responses sent.
fn with_settings<T>(f: impl FnOnce() -> T) -> (T, tempfile_dir::Dir) {
    with_settings_file(
        "[plugin.mssql.connections.prod]\nserver = \"db.example.com\"\nuser = \"sa\"\nread_only = true\n\n\
[plugin.mssql.connections.Test]\nserver = \".\\\\SQLEXPRESS\"\ndatabase = \"Sales\"\nread_only = true\n",
        f,
    )
}

fn with_settings_file<T>(settings: &str, f: impl FnOnce() -> T) -> (T, tempfile_dir::Dir) {
    let dir = tempfile_dir::Dir::new();
    for var in ["APPDATA", "XDG_CONFIG_HOME", "HOME", "USERPROFILE"] {
        std::env::set_var(var, dir.path());
    }
    // Where the plugin reads it on this system (on macOS, under
    // Library/Application Support).
    let file = settings_file();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, settings).unwrap();
    let out = f();
    (out, dir)
}

/// The settings file, as the plugin finds it (with `with_settings`'s
/// folder set).
fn settings_file() -> std::path::PathBuf {
    xcmd_core::config::config_file().expect("a settings folder")
}

/// Runs one request through the plugin; its responses.
fn ask(fake: Fake, request: Request) -> (Vec<Response>, Arc<Mssql<Fake>>) {
    let plugin = Arc::new(Mssql { server: fake });
    (ask_plugin(&plugin, request), plugin)
}

fn ask_plugin<S: Server>(plugin: &Arc<Mssql<S>>, request: Request) -> Vec<Response> {
    let sink = xcmd_plugin_kit::capture();
    let (job, _handle) = Job::detached(request.id());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    if let Err(e) = runtime.block_on(plugin.clone().handle(request.clone(), job)) {
        xcmd_plugin_kit::send(e.response(request.id()));
    }
    let responses = std::mem::take(&mut *sink.lock().unwrap());
    responses
}

fn list(path: &str) -> Request {
    Request::List { id: 7, path: path.into(), base: None }
}

fn items(responses: &[Response]) -> Vec<(String, bool, Vec<Value>)> {
    responses
        .iter()
        .filter_map(|r| match r {
            Response::Items { items, .. } => Some(items.iter().map(|e| (e.name.clone(), e.kind == xcmd_protocol::Kind::Dir, e.values.clone()))),
            _ => None,
        })
        .flatten()
        .collect()
}

fn location(responses: &[Response]) -> (String, Option<String>, Option<String>) {
    responses
        .iter()
        .find_map(|r| match r {
            Response::Location { path, parent, layout, .. } => Some((path.clone(), parent.clone(), layout.clone())),
            _ => None,
        })
        .expect("a location")
}

fn error(responses: &[Response]) -> Option<(Option<String>, String)> {
    responses.iter().find_map(|r| match r {
        Response::Error { code, message, .. } => Some((code.clone(), message.clone())),
        _ => None,
    })
}

fn customers() -> ObjName {
    ObjName::new(Some("dbo"), "Customers")
}

/// The answers that find database Sales and table dbo.Customers (id 42).
fn sales() -> Fake {
    Fake::default()
        .answer(Query::Database { name: "sales".into() }, vec![vec![t("Sales")]])
        .answer(Query::Database { name: "Sales".into() }, vec![vec![t("Sales")]])
        .answer(Query::Object { kind: Kind::Tables, name: ObjName::new(Some("DBO"), "customers") }, vec![vec![Cell::Int(42), t("dbo"), t("Customers")]])
        .answer(Query::Object { kind: Kind::Tables, name: customers() }, vec![vec![Cell::Int(42), t("dbo"), t("Customers")]])
}

#[test]
fn the_top_level_lists_the_saved_connections_and_offers_a_new_one() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((responses, _), _dir) = with_settings(|| ask(Fake::default(), list("")));
    assert_eq!(location(&responses), (String::new(), None, None));
    assert_eq!(
        items(&responses),
        [
            ("Test".to_owned(), true, vec![Value::Text(".\\SQLEXPRESS".into()), Value::Text("Windows (you)".into()), Value::Text("Sales".into())]),
            ("prod".to_owned(), true, vec![Value::Text("db.example.com".into()), Value::Text("sa".into()), Value::Text(String::new())]),
        ]
    );
    let ((responses, _), _dir) = with_settings(|| ask(Fake::default(), Request::Roots { id: 3 }));
    let Response::Roots { items, actions, .. } = &responses[0] else { panic!("{responses:?}") };
    // A connection with a database opens in it.
    assert_eq!(items.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(), ["/Test/Sales", "/prod"]);
    assert_eq!(actions[0].id, "new-connection");
}

#[test]
fn a_server_lists_its_databases_with_their_layout() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let fake = Fake::default().answer(
        Query::Databases { sizes: true },
        vec![
            vec![Cell::Null, t("Sales"), NO, Cell::Int(16 << 20), t("ONLINE"), t("FULL"), Cell::Int(160), Cell::Int(1_700_000_000)],
            vec![Cell::Null, t("Locked"), Cell::Bool(true), Cell::Null, t("ONLINE"), t("SIMPLE"), Cell::Int(150), Cell::Null],
        ],
    );
    // Typed in another letter case: the connection's own name.
    let ((responses, plugin), _dir) = with_settings(|| ask(fake, list("/PROD")));
    assert_eq!(location(&responses), ("/prod".into(), Some(String::new()), Some("databases".into())));
    let listed = items(&responses);
    assert_eq!(listed[0], ("Sales".into(), true, vec![Value::Int(16 << 20), Value::Text("ONLINE".into()), Value::Text("FULL".into()), Value::Int(160), Value::Int(1_700_000_000)]));
    let Response::Items { items, .. } = responses.iter().find(|r| matches!(r, Response::Items { .. })).unwrap() else { unreachable!() };
    assert!(items[1].hidden, "databases one can't open are hidden");
    assert_eq!(plugin.server.asked.lock().unwrap()[0].0, None, "asked in no database");
}

#[test]
fn azure_sql_database_lists_databases_without_sizes() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let fake = Fake::default()
        .fail(Query::Databases { sizes: true }, Failure::new("sql", "Invalid object name 'sys.master_files'. (SQL Server error 208)"))
        .answer(Query::Databases { sizes: false }, vec![vec![Cell::Null, t("app"), NO, Cell::Null]]);
    let ((responses, _), _dir) = with_settings(|| ask(fake, list("/prod")));
    assert_eq!(items(&responses)[0].0, "app");
}

#[test]
fn a_database_holds_its_kinds_and_a_kind_its_objects() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((responses, _), _dir) = with_settings(|| ask(sales(), list("/prod/sales")));
    assert_eq!(location(&responses).0, "/prod/Sales", "the database's name as the server has it");
    let kinds: Vec<String> = items(&responses).into_iter().map(|(n, _, _)| n).collect();
    assert_eq!(kinds, ["Tables", "Views", "Synonyms", "Procedures", "Functions", "Types", "Users", "Schemas"]);
    assert_eq!(location(&responses).2.as_deref(), Some(catalog::DATABASE), "listed in that order, not by name");

    let fake = sales().answer(
        Query::Objects { kind: Kind::Tables },
        vec![
            vec![t("dbo"), t("Customers"), NO, Cell::Int(1250), Cell::Int(81920), Cell::Int(1), Cell::Int(2)],
            vec![t("sales"), t("Order/Lines"), NO, Cell::Int(0), Cell::Int(0), Cell::Null, Cell::Null],
        ],
    );
    let ((responses, plugin), _dir) = with_settings(|| ask(fake, list("/prod/Sales/tables")));
    assert_eq!(location(&responses), ("/prod/Sales/Tables".into(), Some("/prod/Sales".into()), Some("tables".into())));
    let listed = items(&responses);
    assert_eq!(listed[0], ("dbo.Customers".into(), true, vec![Value::Int(1250), Value::Int(81920), Value::Int(1), Value::Int(2)]));
    assert_eq!(listed[1].0, "sales.Order\u{2215}Lines", "a / in a name isn't a separator");
    let asked = plugin.server.asked.lock().unwrap();
    assert_eq!(asked.last().unwrap().0.as_deref(), Some("Sales"), "asked in the database");

    let fake = sales().answer(
        Query::Objects { kind: Kind::Procedures },
        vec![vec![t("dbo"), t("usp_Refresh"), NO, t("Procedure"), Cell::Int(1), Cell::Int(2)]],
    );
    let ((responses, _), _dir) = with_settings(|| ask(fake, list("/prod/Sales/Procedures")));
    assert_eq!(items(&responses)[0], ("dbo.usp_Refresh.sql".into(), false, vec![Value::Text("Procedure".into()), Value::Int(1), Value::Int(2)]));
}

#[test]
fn a_table_is_a_folder_of_its_parts_and_script() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((responses, _), _dir) = with_settings(|| ask(sales(), list("/prod/Sales/Tables/DBO.customers")));
    assert_eq!(location(&responses), ("/prod/Sales/Tables/dbo.Customers".into(), Some("/prod/Sales/Tables".into()), Some(catalog::OBJECT.into())));
    let listed: Vec<(String, bool)> = items(&responses).into_iter().map(|(n, d, _)| (n, d)).collect();
    assert_eq!(
        listed,
        [("Columns", true), ("Keys", true), ("Constraints", true), ("Triggers", true), ("Indexes", true), ("Create.sql", false)].map(|(n, d)| (n.to_owned(), d))
    );
    // In SSMS's order, its script's extension apart as files' are.
    let layout = catalog::layouts().into_iter().find(|l| l.key == catalog::OBJECT).unwrap();
    assert!(layout.ordered);
    assert_eq!(layout.columns.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["name", "ext", catalog::COUNT]);

    let fake = sales().answer(
        Query::Part { part: Part::Columns, id: 42 },
        vec![vec![Cell::Null, t("Id"), NO, Cell::Int(1), t("int"), t("NOT NULL"), Cell::Null, t("IDENTITY(1,1)"), Cell::Null, Cell::Null, NO]],
    );
    let ((responses, _), _dir) = with_settings(|| ask(fake, list("/prod/Sales/Tables/dbo.Customers/Columns")));
    assert_eq!(location(&responses).2.as_deref(), Some("columns"));
    assert_eq!(
        items(&responses)[0],
        ("Id".into(), false, vec![Value::Int(1), Value::Text("int".into()), Value::Text("NOT NULL".into()), Value::Null, Value::Text("IDENTITY(1,1)".into())])
    );
}

#[test]
fn missing_places_are_not_found() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((responses, _), _dir) = with_settings(|| ask(Fake::default(), list("/nope")));
    assert_eq!(error(&responses).unwrap().0.as_deref(), Some(code::NOT_FOUND));
    let fake = Fake::default().answer(Query::Database { name: "Gone".into() }, vec![]);
    let ((responses, _), _dir) = with_settings(|| ask(fake, list("/prod/Gone")));
    assert_eq!(error(&responses).unwrap().0.as_deref(), Some(code::NOT_FOUND));
    let ((responses, _), _dir) = with_settings(|| ask(Fake::default(), list("/prod/Sales/Stuff")));
    assert_eq!(error(&responses).unwrap().0.as_deref(), Some(code::INVALID_PATH));
}

#[test]
fn scripts_are_read_as_files() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let fake = || {
        sales()
            .answer(Query::Object { kind: Kind::Procedures, name: ObjName::new(Some("dbo"), "usp_Refresh") }, vec![vec![Cell::Int(7), t("dbo"), t("usp_Refresh")]])
            .answer(Query::Definition { id: 7 }, vec![vec![t("CREATE PROCEDURE dbo.usp_Refresh AS SELECT 1")]])
    };
    let path = "/prod/Sales/Procedures/dbo.usp_Refresh.sql";
    let ((responses, _), _dir) = with_settings(|| ask(fake(), Request::Read { id: 9, path: path.into(), offset: 0, length: 0, revision: None }));
    let Response::Data { size, revision, data, .. } = &responses[0] else { panic!("{responses:?}") };
    assert_eq!(*size, 44);
    assert!(data.is_empty());
    let revision = revision.clone();
    let ((responses, _), _dir) =
        with_settings(|| ask(fake(), Request::Read { id: 9, path: path.into(), offset: 7, length: 9, revision: Some(revision.clone()) }));
    let Response::Data { data, .. } = &responses[0] else { panic!("{responses:?}") };
    assert_eq!(data, "UFJPQ0VEVVJF", "base64 of PROCEDURE");
    // Changed meanwhile: refused.
    let ((responses, _), _dir) =
        with_settings(|| ask(fake(), Request::Read { id: 9, path: path.into(), offset: 0, length: 4, revision: Some("other".into()) }));
    assert_eq!(error(&responses).unwrap().0.as_deref(), Some("changed"));
    // A folder can't be read.
    let ((responses, _), _dir) =
        with_settings(|| ask(sales(), Request::Read { id: 9, path: "/prod/Sales/Tables".into(), offset: 0, length: 0, revision: None }));
    assert_eq!(error(&responses).unwrap().0.as_deref(), Some(code::UNSUPPORTED));
}

#[test]
fn a_tables_create_script_comes_from_its_parts() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let fake = sales()
        .answer(
            Query::Part { part: Part::Columns, id: 42 },
            vec![vec![Cell::Null, t("Id"), NO, Cell::Int(1), t("int"), t("NOT NULL"), Cell::Null, Cell::Null, Cell::Null, Cell::Null, NO]],
        )
        .answer(Query::Part { part: Part::Keys, id: 42 }, vec![])
        .answer(Query::Part { part: Part::Indexes, id: 42 }, vec![])
        .answer(Query::Part { part: Part::Constraints, id: 42 }, vec![]);
    let path = "/prod/Sales/Tables/dbo.Customers/Create.sql";
    let ((responses, _), _dir) = with_settings(|| ask(fake, Request::Read { id: 9, path: path.into(), offset: 0, length: 0, revision: None }));
    let script = "CREATE TABLE [dbo].[Customers] (\n    [Id] int NOT NULL\n);\n";
    assert!(matches!(&responses[0], Response::Data { size, .. } if *size == script.len() as u64), "{responses:?}");
}

#[test]
fn saved_connections_are_reordered_renamed_and_deleted_at_the_top_only() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((), _dir) = with_settings(|| {
        let (responses, _) = ask(Fake::default(), Request::Reorder { id: 1, path: String::new(), names: vec!["prod".into(), "Test".into()] });
        assert!(error(&responses).is_none(), "{responses:?}");
        let (responses, _) = ask(Fake::default(), Request::Rename { id: 2, path: String::new(), name: "Test".into(), to: "Local".into() });
        assert!(matches!(responses.last(), Some(Response::Done { name: Some(n), .. }) if n == "Local"), "{responses:?}");
        let (responses, _) = ask(Fake::default(), list(""));
        let names: Vec<String> = items(&responses).into_iter().map(|(n, _, _)| n).collect();
        assert_eq!(names, ["prod", "Local"], "the user's order, the new name in its place");
        let (responses, _) = ask(Fake::default(), Request::Rename { id: 3, path: "/prod".into(), name: "Sales".into(), to: "X".into() });
        assert_eq!(error(&responses).unwrap().0.as_deref(), Some(code::UNSUPPORTED));
    });
    let saved = std::fs::read_to_string(settings_file()).unwrap();
    assert!(saved.contains("[plugin.mssql.connections.Local]") && saved.contains("order = [\"prod\", \"Local\"]"), "{saved}");
}

/// Waits until the responses sent so far have one that `found` picks.
fn wait_for<T>(sink: &xcmd_plugin_kit::Sink, what: &str, found: impl Fn(&Response) -> Option<T>) -> T {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(t) = sink.lock().unwrap().iter().find_map(&found) {
            return t;
        }
        assert!(std::time::Instant::now() < deadline, "no {what} in {:?}", sink.lock().unwrap().iter().rev().take(5).collect::<Vec<_>>());
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// dbo.Customers with columns Id (the primary key) and Notes
/// (nvarchar(max)), `rows` rows, in a database without row versions.
fn customers_rows(rows: usize) -> Fake {
    let index = vec![
        Cell::Null, t("PK"), NO, t("clustered"), t("primary key"), Cell::Null, Cell::Null, Cell::Int(0), Cell::Int(1),
        Cell::Bool(true), Cell::Bool(true), t("[Id]"), Cell::Null, Cell::Null,
    ];
    let mut fake = sales()
        .answer(
            Query::GridColumns { id: 42 },
            vec![
                vec![t("Id"), t("int"), t("int"), NO, Cell::Int(4), NO],
                vec![t("Notes"), t("nvarchar"), t("nvarchar(max)"), Cell::Bool(true), Cell::Int(-1), NO],
            ],
        )
        .answer(Query::Part { part: Part::Indexes, id: 42 }, vec![index])
        .answer(Query::Isolation, vec![vec![NO, NO]])
        .answer(Query::RowCount { id: 42 }, vec![vec![Cell::Int(rows as i64)]])
        .answer(
            Query::Raw {
                sql: "SELECT CAST([Notes] AS nvarchar(max)) FROM [dbo].[Customers] WHERE [Id] = CAST(@P1 AS int)".into(),
                params: vec!["7".into()],
            },
            vec![vec![t("the whole note")]],
        );
    fake.stream_rows = (0..rows).map(|i| vec![Cell::Int(i as i64), t(&format!("note {i}")), Cell::Int(12), t(&i.to_string())]).collect();
    fake
}

#[test]
fn a_tables_rows_are_read_as_far_as_asked_and_a_little_more() {
    use std::sync::atomic::Ordering;
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((), _dir) = with_settings(|| {
        let fake = customers_rows(30_000);
        let sent = fake.sent.clone();
        let streamed = fake.streamed.clone();
        let plugin = Arc::new(Mssql { server: fake });
        let sink = xcmd_plugin_kit::capture();
        let (job, handle) = Job::detached(50);
        let open = Request::RowsOpen { id: 50, path: "/prod/Sales/Tables/dbo.Customers".into(), sort: vec![] };
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let session = runtime.spawn(plugin.clone().handle(open, job));

        let (columns, estimate, cells, note) = wait_for(&sink, "schema", |r| match r {
            Response::Schema { columns, rows_estimate, cells, note, .. } => Some((columns.clone(), *rows_estimate, *cells, note.clone())),
            _ => None,
        });
        assert_eq!(columns.iter().map(|c| (c.name.as_str(), c.kind.as_str(), c.key)).collect::<Vec<_>>(), [("Id", "number", true), ("Notes", "text", false)]);
        assert_eq!((estimate, cells, note.as_deref()), (Some(30_000), true, Some("Dirty read")));

        handle.command(Request::RowsFetch { id: 51, target: 50, offset: 100, limit: 3, to_end: false });
        let rows = wait_for(&sink, "rows", |r| match r {
            Response::Rows { id: 51, offset: 100, rows } => Some(rows.clone()),
            _ => None,
        });
        assert_eq!(rows[0], [RowValue::Int(100), RowValue::Text("note 100".into())]);
        assert_eq!(rows.len(), 3);
        // (The columns are sent before the query is run, the rows after.)
        assert!(streamed.lock().unwrap()[0].starts_with("SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED;\nSELECT [Id], LEFT([Notes], 1000)"));
        // Read ahead past it, then the server is kept waiting.
        let ahead = 103 + xcmd_plugin_kit::sql::grid::READ_AHEAD;
        wait_for(&sink, "read ahead", |r| matches!(r, Response::RowsStatus { read, .. } if *read == ahead).then_some(()));
        std::thread::sleep(std::time::Duration::from_millis(100));
        let read = sent.load(Ordering::Relaxed) as u64;
        assert!(read < ahead + 100, "the server was read to {read}, past what was wanted");

        // Its full value, by the row's key.
        handle.command(Request::Cell { id: 52, target: 50, row: 7, column: "Notes".into() });
        let text = wait_for(&sink, "cell", |r| match r {
            Response::CellValue { id: 52, text, cut: false, .. } => Some(text.clone()),
            _ => None,
        });
        assert_eq!(text, "the whole note");

        // To the end: every row, then complete.
        handle.command(Request::RowsFetch { id: 53, target: 50, offset: 29_990, limit: 100, to_end: true });
        let rows = wait_for(&sink, "the last rows", |r| match r {
            Response::Rows { id: 53, rows, .. } => Some(rows.len()),
            _ => None,
        });
        assert_eq!(rows, 10);
        wait_for(&sink, "complete", |r| matches!(r, Response::RowsStatus { read: 30_000, complete: true, .. }).then_some(()));

        // Closed (the grid closed): cancelled.
        handle.cancel();
        let result = runtime.block_on(session).unwrap();
        assert_eq!(result.unwrap_err().code, code::CANCELLED);
    });
}

#[test]
fn an_idle_query_is_closed_and_run_again_past_the_rows_read() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let fake = customers_rows(30_000);
    let streamed = fake.streamed.clone();
    let columns = fake.answers[&format!("{:?}", Query::GridColumns { id: 42 })].clone();
    let indexes = fake.answers[&format!("{:?}", Query::Part { part: Part::Indexes, id: 42 })].clone();
    let plan = crate::rows::Plan::new("[dbo].[Customers]".into(), &columns, &indexes);
    let sql = plan.sql(&[], "SNAPSHOT").unwrap();
    let table = crate::rows::Table { conn: "prod".into(), db: "Sales".into(), plan, sql, idle: std::time::Duration::from_millis(50) };
    let sink = xcmd_plugin_kit::capture();
    let (job, handle) = Job::detached(50);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let fake = Arc::new(fake);
    let server = fake.clone();
    let session = runtime.spawn(async move { crate::rows::serve(&*server, job, table).await });
    handle.command(Request::RowsFetch { id: 51, target: 50, offset: 0, limit: 3, to_end: false });
    wait_for(&sink, "rows", |r| matches!(r, Response::Rows { id: 51, .. }).then_some(()));
    // Asked nothing for a while: closed. Then past what was read: run
    // again, the rows read before skipped.
    std::thread::sleep(std::time::Duration::from_millis(300));
    let past = 3 + xcmd_plugin_kit::sql::grid::READ_AHEAD + 5;
    handle.command(Request::RowsFetch { id: 52, target: 50, offset: past, limit: 2, to_end: false });
    let rows = wait_for(&sink, "rows past", |r| match r {
        Response::Rows { id: 52, rows, .. } => Some(rows.clone()),
        _ => None,
    });
    assert_eq!(rows[0][0], RowValue::Int(past as i64), "continues where it was");
    assert_eq!(streamed.lock().unwrap().len(), 2, "run again");
    wait_for(&sink, "reopened", |r| matches!(r, Response::RowsStatus { reopened: true, .. }).then_some(()));
    handle.cancel();
    assert_eq!(runtime.block_on(session).unwrap().unwrap_err().code, code::CANCELLED);
}

#[test]
fn only_tables_and_views_open_as_rows_and_unsortable_columns_are_refused() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let fake = || customers_rows(1);
    let open = |path: &str, sort: Vec<xcmd_protocol::SortKey>| Request::RowsOpen { id: 50, path: path.into(), sort };
    let ((responses, _), _dir) = with_settings(|| ask(fake(), open("/prod/Sales/Tables", vec![])));
    assert_eq!(error(&responses).unwrap().0.as_deref(), Some(code::UNSUPPORTED));
    let ((responses, _), _dir) = with_settings(|| ask(fake(), open("/prod/Sales/Procedures/dbo.p.sql", vec![])));
    assert_eq!(error(&responses).unwrap().0.as_deref(), Some(code::UNSUPPORTED));
    let sort = vec![xcmd_protocol::SortKey { column: "Missing".into(), desc: false }];
    let ((responses, _), _dir) = with_settings(|| ask(fake(), open("/prod/Sales/Tables/dbo.Customers", sort)));
    assert_eq!(error(&responses).unwrap().0.as_deref(), Some(code::INVALID_VALUE));
}

/// Walks a real server: its databases, every kind of object in one, the
/// parts of the first table and view, and a script of each kind; fails on
/// any error (an SQL mistake shows here). Set `XCMD_MSSQL_TEST` to
/// `server;user;password` (user empty: Windows sign-in as yourself), and
/// optionally `XCMD_MSSQL_TEST_DB` to the database to walk:
///
/// ```text
/// $env:XCMD_MSSQL_TEST = "localhost,1433;sa;Secret123!"
/// cargo test -p xcmd-plugin-mssql real_server -- --ignored --nocapture
/// ```
#[test]
#[ignore = "needs a SQL Server; set XCMD_MSSQL_TEST"]
fn real_server_can_be_walked() {
    let Ok(spec) = std::env::var("XCMD_MSSQL_TEST") else {
        eprintln!("XCMD_MSSQL_TEST isn't set: nothing to walk");
        return;
    };
    let mut spec = spec.splitn(3, ';');
    let (server, user, password) = (spec.next().unwrap_or_default(), spec.next().unwrap_or_default(), spec.next().unwrap_or_default());
    let _lock = xcmd_plugin_kit::capture_lock();
    let settings = format!(
        "[plugin.mssql.connections.real]\nserver = {server:?}\nuser = {user:?}\ntrust_server_certificate = true\nread_only = true\n"
    );
    let ((), _dir) = with_settings_file(&settings, || {
        let real = crate::server::SqlServer::new();
        real.remember_password("real", password);
        let plugin = Arc::new(Mssql { server: real });
        let mut asked = 0;
        let mut get = |request: Request| {
            asked += 1;
            let what = format!("{request:?}");
            let responses = ask_plugin(&plugin, request);
            if let Some((code, message)) = error(&responses) {
                panic!("{what}\n  failed: {message} ({code:?})");
            }
            responses
        };
        let path = |p: &str| -> String { p.to_owned() };
        let databases = items(&get(list("/real")));
        eprintln!("{} databases", databases.len());
        let db = std::env::var("XCMD_MSSQL_TEST_DB").unwrap_or_else(|_| {
            ["master"].iter().map(|s| s.to_string()).chain(databases.iter().map(|d| d.0.clone())).find(|d| d != "tempdb").unwrap()
        });
        for kind in Kind::ALL {
            let folder = path(&format!("/real/{db}/{}", kind.folder()));
            let objects = items(&get(list(&folder)));
            eprintln!("{folder}: {}", objects.len());
            let Some((first, is_folder, _)) = objects.first().cloned() else { continue };
            let object = format!("{folder}/{first}");
            if is_folder {
                for part in kind.parts() {
                    let part = format!("{object}/{}", part.folder());
                    let members = items(&get(list(&part)));
                    eprintln!("{part}: {}", members.len());
                    if let Some((trigger, false, _)) = members.first().filter(|_| part.ends_with("/Triggers")) {
                        get(Request::Read { id: 9, path: format!("{part}/{trigger}"), offset: 0, length: 0, revision: None });
                    }
                }
                get(Request::Read { id: 9, path: format!("{object}/Create.sql"), offset: 0, length: 0, revision: None });
            } else {
                get(Request::Read { id: 9, path: object, offset: 0, length: 0, revision: None });
            }
        }
        // The first table's rows, as F3 shows them, sorted by its first
        // sortable column.
        let tables = items(&get(list(&format!("/real/{db}/Tables"))));
        if let Some((table, ..)) = tables.first() {
            let sink = xcmd_plugin_kit::capture();
            let path = format!("/real/{db}/Tables/{table}");
            let (job, handle) = Job::detached(70);
            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
            let open = |sort| Request::RowsOpen { id: 70, path: path.clone(), sort };
            let session = runtime.spawn(plugin.clone().handle(open(vec![]), job));
            let columns = wait_for(&sink, "schema", |r| match r {
                Response::Schema { columns, .. } => Some(columns.clone()),
                Response::Error { message, .. } => panic!("{path}: {message}"),
                _ => None,
            });
            handle.command(Request::RowsFetch { id: 71, target: 70, offset: 0, limit: 50, to_end: false });
            let rows = wait_for(&sink, "rows", |r| match r {
                Response::Rows { id: 71, rows, .. } => Some(rows.len()),
                Response::Error { message, .. } => panic!("{path}: {message}"),
                _ => None,
            });
            eprintln!("{path}: {} columns, {rows} rows", columns.len());
            handle.cancel();
            let _ = runtime.block_on(session);
            if let Some(first) = columns.iter().find(|c| c.sortable) {
                let sink = xcmd_plugin_kit::capture();
                let (job, handle) = Job::detached(72);
                let sort = vec![xcmd_protocol::SortKey { column: first.name.clone(), desc: true }];
                let session = runtime.spawn(plugin.clone().handle(Request::RowsOpen { id: 72, path: path.clone(), sort }, job));
                handle.command(Request::RowsFetch { id: 73, target: 72, offset: 0, limit: 50, to_end: false });
                wait_for(&sink, "sorted rows", |r| match r {
                    Response::Rows { id: 73, .. } => Some(()),
                    Response::Error { message, .. } => panic!("{path} sorted by {}: {message}", first.name),
                    _ => None,
                });
                handle.cancel();
                let _ = runtime.block_on(session);
            }
        }
        eprintln!("{asked} requests, no errors");
    });
}

/// A temporary folder, removed when dropped (no extra dependency).
mod tempfile_dir {
    pub struct Dir(std::path::PathBuf);

    impl Dir {
        pub fn new() -> Dir {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!("xcmd-mssql-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir_all(&path).unwrap();
            Dir(path)
        }

        pub fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[test]
fn each_connection_has_a_console_and_the_top_level_none() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((), _dir) = with_settings(|| {
        let context = |responses: &[Response]| {
            responses.iter().find_map(|r| match r {
                Response::ShellContext { path, key, .. } => Some((path.clone(), key.clone())),
                _ => None,
            })
        };
        let (top, plugin) = ask(sales(), list(""));
        assert_eq!(context(&top), Some((String::new(), None)));
        let db = ask_plugin(&plugin, list("/prod/Sales"));
        let tables = ask_plugin(&plugin, list("/PROD/sales"));
        let (db, tables) = (context(&db).unwrap(), context(&tables).unwrap());
        assert_eq!(db.0, "/prod/Sales");
        assert!(db.1.as_deref().is_some_and(|k| k.starts_with("prod:")), "{db:?}");
        assert_eq!(db.1, tables.1, "one console for the whole connection");
    });
}

/// What the console wrote so far, as text without colors.
fn console_text(sink: &xcmd_plugin_kit::Sink) -> String {
    use base64::Engine;
    let bytes: Vec<u8> = sink
        .lock()
        .unwrap()
        .iter()
        .filter_map(|r| match r {
            Response::ShellData { data, .. } => base64::engine::general_purpose::STANDARD.decode(data).ok(),
            _ => None,
        })
        .flatten()
        .collect();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() || c == '~' {
                    break;
                }
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

fn typing(id: u64, text: &str) -> Request {
    use base64::Engine;
    Request::ShellInput { id, data: base64::engine::general_purpose::STANDARD.encode(text) }
}

#[test]
fn the_console_runs_batches_follows_the_panel_and_is_followed() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((), _dir) = with_settings(|| {
        let mut fake = sales();
        let column = |name: &str, number: bool| ConsoleColumn { name: name.into(), number };
        fake.console = Arc::new(HashMap::from([
            ("SELECT DB_NAME(), @@TRANCOUNT".to_owned(), vec![Event::Columns(vec![column("", false), column("", true)]), Event::Row(vec![Some("Sales".into()), Some("0".into())])]),
            (
                "select name, id from t;".to_owned(),
                vec![Event::Columns(vec![column("name", false), column("id", true)]), Event::Row(vec![Some("Ann".into()), Some("7".into())]), Event::Row(vec![None, Some("12".into())]), Event::Count(2)],
            ),
            (
                "select 1\nselect x;".to_owned(),
                vec![Event::Error { number: 207, class: 16, state: 1, line: 2, procedure: String::new(), message: "Invalid column name 'x'.".into() }],
            ),
            ("begin tran;".to_owned(), vec![Event::Transaction(true)]),
            ("use Archive".to_owned(), vec![Event::Database("Archive".into())]),
            ("print 'hello';".to_owned(), vec![Event::Message("hello".into())]),
        ]));
        let ran = fake.ran.clone();
        let plugin = Arc::new(Mssql { server: fake });
        let sink = xcmd_plugin_kit::capture();
        let (job, handle) = Job::detached(80);
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let open = Request::ShellOpen { id: 80, path: "/prod/Sales/Tables".into(), cols: 80, rows: 24 };
        let shell = runtime.spawn(plugin.clone().handle(open, job));
        let cwd = |path: &'static str| move |r: &Response| matches!(r, Response::ShellCwd { path: p, .. } if p == path).then_some(());
        let shown = |what: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !console_text(&sink).contains(what) {
                assert!(std::time::Instant::now() < deadline, "no {what:?} in {}", console_text(&sink));
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };

        // In the panel's database, which it then reports.
        wait_for(&sink, "the first prompt", cwd("/prod/Sales/Tables"));
        assert_eq!(ran.lock().unwrap()[..2], ["USE [Sales]".to_owned(), "SELECT DB_NAME(), @@TRANCOUNT".to_owned()]);
        shown("prod/Sales> ");

        // A trailing ; runs it: a table, the count, the time taken.
        handle.command(typing(80, "select name, id from t;\r"));
        shown("(2 rows affected)");
        let text = console_text(&sink);
        assert!(text.contains(" name │ id\n") && text.contains(" Ann  │  7\n") && text.contains(" NULL │ 12\n"), "{text}");
        shown("Completed in ");

        // :out: the next result to a file, not the screen.
        handle.command(typing(80, ":out names.csv\r"));
        shown("The next result goes to ");
        handle.command(typing(80, "select name, id from t;\r"));
        shown("2 rows written to ");
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap();
        let csv = std::fs::read_to_string(std::path::Path::new(&home).join("names.csv")).unwrap();
        assert_eq!(csv.lines().count(), 3, "{csv}");

        // Without one, Enter waits for more; errors give their line.
        handle.command(typing(80, "select 1\rselect x;\r"));
        shown("Msg 207, Level 16, State 1, Line 2\nInvalid column name 'x'.");
        handle.command(typing(80, "print 'hello';\r"));
        shown("hello\n");

        // USE moves the panel; a transaction shows in the prompt.
        handle.command(typing(80, "use Archive\rgo\r"));
        wait_for(&sink, "the panel moved", cwd("/prod/Archive"));
        handle.command(typing(80, "begin tran;\r"));
        shown("prod/Archive*> ");

        // The panel moved: so does the console.
        handle.command(Request::ShellCd { id: 80, path: "/prod/Sales/Views".into() });
        wait_for(&sink, "the console moved", cwd("/prod/Sales/Views"));
        assert_eq!(ran.lock().unwrap().last().map(String::as_str), Some("USE [Sales]"));

        // Ctrl+C stops a batch running.
        handle.command(typing(80, "waitfor delay '1:00';\r"));
        while !ran.lock().unwrap().iter().any(|s| s.starts_with("waitfor")) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        handle.command(typing(80, "\x03"));
        shown("Cancelled after ");

        // From xcmd's command line (Ctrl+Enter after it), or with F5: runs
        // without a ;.
        handle.command(typing(80, "\x1b[200~select @@version\x1b[201~\x1b[27;5;13~"));
        handle.command(typing(80, "select 2\x1b[15~"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ran.lock().unwrap().iter().any(|s| s == "select 2") {
            assert!(std::time::Instant::now() < deadline, "{:?}", ran.lock().unwrap());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(ran.lock().unwrap().iter().any(|s| s == "select @@version"));

        // exit: warned first, with a transaction open.
        handle.command(typing(80, "exit\r"));
        shown("A transaction is open");
        handle.command(typing(80, "exit\r"));
        runtime.block_on(shell).unwrap().unwrap();
        assert!(sink.lock().unwrap().iter().any(|r| matches!(r, Response::Done { id: 80, .. })));
    });
}

#[test]
fn modules_show_when_they_changed_and_hide_when_they_were_created() {
    let shown = |key: &str| -> Vec<String> {
        let layout = crate::catalog::layouts().into_iter().find(|l| l.key == key).unwrap();
        layout.columns.iter().filter(|c| c.visible && ["created", "modified"].contains(&c.key.as_str())).map(|c| c.key.clone()).collect()
    };
    assert_eq!(shown("databases"), ["created"]);
    for key in ["tables", "views", "procedures", "functions", "triggers"] {
        assert_eq!(shown(key), ["modified"], "{key}");
    }
    for key in ["types", "synonyms", "users"] {
        assert!(shown(key).is_empty(), "{key}");
    }
}

#[test]
fn a_folder_counts_what_a_database_kind_or_a_table_part_holds() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let details = |path: &str, names: &[&str]| Request::Details {
        id: 1,
        path: path.into(),
        names: names.iter().map(|n| n.to_string()).collect(),
        columns: vec![catalog::COUNT.into()],
    };
    let counts = |responses: &[Response]| -> Vec<(String, Value)> {
        responses
            .iter()
            .flat_map(|r| match r {
                Response::Details { items, .. } => items.iter().map(|i| (i.name.clone(), i.values[0].1.clone())).collect(),
                _ => Vec::new(),
            })
            .collect()
    };
    let row = || vec![t("dbo"), t("x"), NO, Cell::Null, Cell::Null, Cell::Null, Cell::Null];
    let fake = sales().answer(Query::Objects { kind: Kind::Tables }, vec![row(), row()]).answer(Query::Objects { kind: Kind::Views }, vec![]);
    let ((responses, _), _dir) = with_settings(|| ask(fake, details("/prod/Sales", &["Tables", "Views", "Nope"])));
    assert_eq!(counts(&responses), [("Tables".into(), Value::Int(2)), ("Views".into(), Value::Int(0)), ("Nope".into(), Value::Null)]);
    // A table's parts; its script has none.
    let fake = sales().answer(Query::Part { part: Part::Keys, id: 42 }, vec![row(), row(), row()]);
    let ((responses, _), _dir) = with_settings(|| ask(fake, details("/prod/Sales/Tables/dbo.Customers", &["Keys", SCRIPT])));
    assert_eq!(counts(&responses), [("Keys".into(), Value::Int(3)), (SCRIPT.into(), Value::Null)]);
}
