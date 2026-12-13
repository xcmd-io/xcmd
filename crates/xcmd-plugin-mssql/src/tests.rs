//! The plugin's requests against a fake server, with saved connections in
//! a temporary settings file.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use xcmd_plugin_kit::{Failure, Job, Plugin, Result};
use xcmd_protocol::{code, Request, Response, Value};

use crate::catalog::{Cell, Query, Rows, Server};
use crate::paths::{Kind, ObjName, Part};
use crate::plugin::Mssql;

/// Answers each query (by its `Debug`) with set rows; records what was
/// asked, in which database.
#[derive(Default)]
struct Fake {
    answers: HashMap<String, Rows>,
    errors: HashMap<String, Failure>,
    asked: Mutex<Vec<(Option<String>, String)>>,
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
    async fn query(&self, _job: &mut Job, conn: &str, db: Option<&str>, query: &Query) -> Result<Rows> {
        assert_eq!(conn, "prod", "connections are named as saved");
        let key = format!("{query:?}");
        self.asked.lock().unwrap().push((db.map(str::to_owned), key.clone()));
        if let Some(failure) = self.errors.get(&key) {
            return Err(failure.clone());
        }
        self.answers.get(&key).cloned().ok_or_else(|| Failure::new("sql", format!("no answer for {key}")))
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
    std::fs::create_dir_all(dir.path().join("xcmd")).unwrap();
    std::fs::write(dir.path().join("xcmd").join("settings.toml"), settings).unwrap();
    for var in ["APPDATA", "XDG_CONFIG_HOME", "HOME"] {
        std::env::set_var(var, dir.path());
    }
    let out = f();
    (out, dir)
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
    assert_eq!(kinds, ["Tables", "Views", "Procedures", "Functions", "Synonyms", "Types", "Schemas", "Users"]);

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
    assert_eq!(location(&responses), ("/prod/Sales/Tables/dbo.Customers".into(), Some("/prod/Sales/Tables".into()), None));
    let listed: Vec<(String, bool)> = items(&responses).into_iter().map(|(n, d, _)| (n, d)).collect();
    assert_eq!(
        listed,
        [("Columns", true), ("Keys", true), ("Indexes", true), ("Constraints", true), ("Triggers", true), ("Create.sql", false)].map(|(n, d)| (n.to_owned(), d))
    );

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
    let ((), dir) = with_settings(|| {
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
    let saved = std::fs::read_to_string(dir.path().join("xcmd").join("settings.toml")).unwrap();
    assert!(saved.contains("[plugin.mssql.connections.Local]") && saved.contains("order = [\"prod\", \"Local\"]"), "{saved}");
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
