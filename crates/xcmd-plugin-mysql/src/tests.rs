//! The plugin's requests against a fake server, with saved connections in
//! a temporary settings file.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use xcmd_plugin_kit::{Failure, Job, Plugin, Result};
use xcmd_protocol::{code, Request, Response, RowValue, Value};

use crate::catalog::{Cell, ConsoleColumn, Event, Query, Ran, Rows, Server, Session};
use crate::paths::{Kind, Part};
use crate::plugin::MySqlPlugin;

/// Answers each query (by its `Debug`) with set rows; records what was
/// asked.
#[derive(Default)]
struct Fake {
    answers: HashMap<String, Rows>,
    errors: HashMap<String, Failure>,
    asked: Mutex<Vec<String>>,
    /// What a stream sends, and the queries streamed.
    stream_rows: Rows,
    streamed: Arc<Mutex<Vec<String>>>,
    /// Rows sent by streams so far (how far the server got).
    sent: Arc<std::sync::atomic::AtomicUsize>,
    /// What the console's statements send back, by their text; the
    /// statements run.
    console: Arc<HashMap<String, Vec<Event>>>,
    ran: Arc<Mutex<Vec<String>>>,
}

/// The console's connection to the fake: answers statements as set; one
/// holding SLEEP runs until stopped.
struct FakeSession {
    answers: Arc<HashMap<String, Vec<Event>>>,
    ran: Arc<Mutex<Vec<String>>>,
}

impl Session for FakeSession {
    async fn run(&mut self, sql: &str, events: &tokio::sync::mpsc::Sender<Event>, stop: &mut tokio::sync::watch::Receiver<bool>) -> Result<Ran> {
        self.ran.lock().unwrap().push(sql.to_owned());
        if sql.to_ascii_lowercase().contains("sleep") {
            let _ = stop.wait_for(|&s| s).await;
            return Ok(Ran::Stopped);
        }
        let mut answer = self.answers.get(sql).cloned().unwrap_or_else(|| vec![Event::Done { affected: 0, info: String::new() }]);
        if let Some(db) = sql.strip_prefix("USE `").and_then(|s| s.strip_suffix('`')) {
            answer = vec![Event::Done { affected: 0, info: String::new() }, Event::Database(db.to_owned())];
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

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

impl Server for Fake {
    type Session = FakeSession;

    async fn session(&self, _job: &mut Job, conn: &str) -> Result<FakeSession> {
        assert_eq!(conn, "prod");
        Ok(FakeSession { answers: self.console.clone(), ran: self.ran.clone() })
    }

    async fn query(&self, _job: &mut Job, conn: &str, query: &Query) -> Result<Rows> {
        assert_eq!(conn, "prod", "connections are named as saved");
        let key = format!("{query:?}");
        self.asked.lock().unwrap().push(key.clone());
        if let Some(failure) = self.errors.get(&key) {
            return Err(failure.clone());
        }
        self.answers.get(&key).cloned().ok_or_else(|| Failure::new("sql", format!("no answer for {key}")))
    }

    async fn stream(&self, _job: &mut Job, conn: &str, sql: String) -> Result<crate::catalog::RowStream> {
        assert_eq!(conn, "prod");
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

fn n(i: i64) -> Cell {
    Cell::Int(i)
}

const NO: Cell = Cell::Int(0);

mod settings_dir {
    pub struct Dir(std::path::PathBuf);

    impl Dir {
        pub fn new() -> Dir {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!("xcmd-mysql-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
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

/// A settings folder with connections `prod` and `Local` (opening in
/// database shop), used as the settings while `f` runs.
fn with_settings<T>(f: impl FnOnce() -> T) -> (T, settings_dir::Dir) {
    let dir = settings_dir::Dir::new();
    for var in ["APPDATA", "XDG_CONFIG_HOME", "HOME", "USERPROFILE"] {
        std::env::set_var(var, dir.path());
    }
    let file = xcmd_core::config::config_file().expect("a settings folder");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        file,
        "[plugin.mysql.connections.prod]\nserver = \"db.example.com\"\nuser = \"root\"\nread_only = true\n\n\
[plugin.mysql.connections.Local]\nserver = \"/run/mysqld/mysqld.sock\"\nuser = \"ann\"\ndatabase = \"shop\"\nread_only = true\n",
    )
    .unwrap();
    let out = f();
    (out, dir)
}

/// Runs one request through the plugin; its responses.
fn ask(fake: Fake, request: Request) -> (Vec<Response>, Arc<MySqlPlugin<Fake>>) {
    let plugin = Arc::new(MySqlPlugin { server: fake });
    (ask_plugin(&plugin, request), plugin)
}

fn ask_plugin<S: Server>(plugin: &Arc<MySqlPlugin<S>>, request: Request) -> Vec<Response> {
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

fn names(responses: &[Response]) -> Vec<String> {
    items(responses).into_iter().map(|(name, ..)| name).collect()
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

fn object(kind: Kind, name: &str) -> Query {
    Query::Object { db: "shop".into(), kind, name: name.into() }
}

/// The answers that find database shop and table customers.
fn shop() -> Fake {
    Fake::default()
        .answer(Query::Database { name: "shop".into() }, vec![vec![t("shop")]])
        .answer(Query::Database { name: "SHOP".into() }, vec![vec![t("shop")]])
        .answer(object(Kind::Tables, "customers"), vec![vec![t("customers")]])
        .answer(object(Kind::Tables, "Customers"), vec![vec![t("customers")]])
}

#[test]
fn the_top_level_lists_the_saved_connections_and_offers_a_new_one() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((responses, _), _dir) = with_settings(|| ask(Fake::default(), list("")));
    assert_eq!(location(&responses), (String::new(), None, None));
    assert_eq!(
        items(&responses),
        [
            ("Local".to_owned(), true, vec![Value::Text("/run/mysqld/mysqld.sock".into()), Value::Text("ann".into()), Value::Text("shop".into())]),
            ("prod".to_owned(), true, vec![Value::Text("db.example.com".into()), Value::Text("root".into()), Value::Text(String::new())]),
        ]
    );
    let ((responses, _), _dir) = with_settings(|| ask(Fake::default(), Request::Roots { id: 3 }));
    let Response::Roots { items, actions, .. } = &responses[0] else { panic!("{responses:?}") };
    // A connection with a database opens in it.
    assert_eq!(items.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(), ["/Local/shop", "/prod"]);
    assert_eq!(actions[0].id, "new-connection");
}

#[test]
fn a_server_lists_its_databases_and_their_sizes_on_screen() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let fake = Fake::default()
        .answer(
            Query::Databases,
            vec![
                vec![t("mysql"), n(1), t("utf8mb4"), t("utf8mb4_0900_ai_ci")],
                vec![t("shop"), NO, t("utf8mb4"), t("utf8mb4_general_ci")],
                vec![t("a/b"), NO, t("latin1"), t("latin1_swedish_ci")],
            ],
        )
        .answer(Query::DatabaseSize { db: "shop".into() }, vec![vec![n(81920)]])
        .answer(Query::DatabaseSize { db: "a/b".into() }, vec![vec![Cell::Null]]);
    let ((responses, plugin), _dir) = with_settings(|| ask(fake, list("/prod")));
    assert_eq!(location(&responses), ("/prod".into(), Some(String::new()), Some("databases".into())));
    let found = items(&responses);
    assert_eq!(found[1], ("shop".into(), true, vec![Value::Text("utf8mb4".into()), Value::Text("utf8mb4_general_ci".into())]));
    assert_eq!(found[2].0, "a\u{2215}b");
    assert!(responses.iter().any(|r| matches!(r, Response::Items { items, .. } if items[0].hidden && !items[1].hidden)), "system databases are hidden");
    let ((responses, _), _dir) = with_settings(|| {
        let details = Request::Details { id: 8, path: "/prod".into(), names: vec!["shop".into(), "a\u{2215}b".into()], columns: vec!["size".into()] };
        (ask_plugin(&plugin, details), ())
    });
    let Some(Response::Details { items, .. }) = responses.first() else { panic!("{responses:?}") };
    assert_eq!(items[0].values, [("size".to_owned(), Value::Int(81920))]);
    assert_eq!(items[1].values, [("size".to_owned(), Value::Null)]);
}

#[test]
fn a_database_holds_its_kinds_and_a_kind_its_objects() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((responses, _), _dir) = with_settings(|| ask(shop(), list("/prod/SHOP")));
    assert_eq!(location(&responses).0, "/prod/shop", "as the server names it");
    assert_eq!(names(&responses), ["Tables", "Views", "Procedures", "Functions", "Events", "Users"]);

    let tables = shop().answer(
        Query::Objects { db: "shop".into(), kind: Kind::Tables },
        vec![vec![t("customers"), NO, n(1200), n(163840), t("InnoDB"), n(1_700_000_000), Cell::Null, t("Who buys")]],
    );
    let ((responses, _), _dir) = with_settings(|| ask(tables, list("/prod/shop/tables")));
    assert_eq!(location(&responses), ("/prod/shop/Tables".into(), Some("/prod/shop".into()), Some("tables".into())));
    assert_eq!(
        items(&responses),
        [(
            "customers".into(),
            true,
            vec![Value::Int(1200), Value::Int(163840), Value::Text("InnoDB".into()), Value::Int(1_700_000_000), Value::Null, Value::Text("Who buys".into())]
        )]
    );

    let procedures = shop().answer(
        Query::Objects { db: "shop".into(), kind: Kind::Procedures },
        vec![vec![t("refresh"), NO, t("root@%"), n(1), n(2)]],
    );
    let ((responses, _), _dir) = with_settings(|| ask(procedures, list("/prod/shop/Procedures")));
    assert_eq!(items(&responses), [("refresh.sql".into(), false, vec![Value::Text("root@%".into()), Value::Int(1), Value::Int(2)])]);
}

#[test]
fn a_table_is_a_folder_of_its_parts_and_script() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((responses, _), _dir) = with_settings(|| ask(shop(), list("/prod/shop/Tables/Customers")));
    assert_eq!(location(&responses), ("/prod/shop/Tables/customers".into(), Some("/prod/shop/Tables".into()), Some("object".into())));
    assert_eq!(names(&responses), ["Columns", "Keys", "Constraints", "Triggers", "Indexes", "Create.sql"]);

    let columns = shop().answer(
        Query::Part { db: "shop".into(), table: "customers".into(), part: Part::Columns },
        vec![vec![t("id"), NO, n(1), t("int unsigned"), t("NOT NULL"), Cell::Null, t("auto_increment"), Cell::Null, t("")]],
    );
    let ((responses, _), _dir) = with_settings(|| ask(columns, list("/prod/shop/Tables/customers/Columns")));
    assert_eq!(location(&responses).2.as_deref(), Some("columns"));
    assert_eq!(items(&responses)[0].2[..5], [Value::Int(1), Value::Text("int unsigned".into()), Value::Text("NOT NULL".into()), Value::Null, Value::Text("auto_increment".into())]);
}

#[test]
fn check_constraints_are_found_on_mariadb_and_mysql_alike() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let part = || Query::Part { db: "shop".into(), table: "customers".into(), part: Part::Constraints };
    let mysql = || Query::ChecksMysql { db: "shop".into(), table: "customers".into() };
    let check = vec![vec![t("chk_age"), NO, t("CHECK"), t("(`age` >= 0)")]];
    // MariaDB: as asked.
    let ((responses, _), _dir) = with_settings(|| ask(shop().answer(part(), check.clone()), list("/prod/shop/Tables/customers/Constraints")));
    assert_eq!(names(&responses), ["chk_age"]);
    // MySQL 8: no TABLE_NAME, so asked again its way.
    let fake = shop().fail(part(), Failure::new("sql", "Unknown column 'TABLE_NAME' in 'where clause' (error 1054)")).answer(mysql(), check);
    let ((responses, plugin), _dir) = with_settings(|| ask(fake, list("/prod/shop/Tables/customers/Constraints")));
    assert_eq!(names(&responses), ["chk_age"]);
    assert!(plugin.server.asked().contains(&format!("{:?}", mysql())));
    // MySQL 5.7: none.
    let fake = shop().fail(part(), Failure::new("sql", "Unknown table 'CHECK_CONSTRAINTS' in information_schema (error 1109)"));
    let ((responses, _), _dir) = with_settings(|| ask(fake, list("/prod/shop/Tables/customers/Constraints")));
    assert!(error(&responses).is_none(), "{responses:?}");
    assert!(names(&responses).is_empty());
}

#[test]
fn missing_places_are_not_found() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let fake = Fake::default().answer(Query::Database { name: "nope".into() }, Vec::new());
    let ((responses, _), _dir) = with_settings(|| ask(fake, list("/prod/nope")));
    assert_eq!(error(&responses).map(|e| e.0), Some(Some(code::NOT_FOUND.to_owned())));
    let fake = shop().answer(object(Kind::Tables, "ghost"), Vec::new());
    let ((responses, _), _dir) = with_settings(|| ask(fake, list("/prod/shop/Tables/ghost")));
    assert_eq!(error(&responses).map(|e| e.0), Some(Some(code::NOT_FOUND.to_owned())));
    let ((responses, _), _dir) = with_settings(|| ask(Fake::default(), list("/nobody")));
    assert_eq!(error(&responses).map(|e| e.0), Some(Some(code::NOT_FOUND.to_owned())));
}

/// Reads a whole `.sql` file through the plugin.
fn read_script(fake: Fake, path: &str) -> String {
    use base64::Engine;
    let plugin = Arc::new(MySqlPlugin { server: fake });
    let meta = ask_plugin(&plugin, Request::Read { id: 9, path: path.into(), offset: 0, length: 0, revision: None });
    let Some(Response::Data { size, revision, .. }) = meta.first() else { panic!("{meta:?}") };
    let data = ask_plugin(&plugin, Request::Read { id: 10, path: path.into(), offset: 0, length: *size, revision: Some(revision.clone()) });
    let Some(Response::Data { data, .. }) = data.first() else { panic!("{data:?}") };
    String::from_utf8(base64::engine::general_purpose::STANDARD.decode(data).unwrap()).unwrap()
}

#[test]
fn scripts_are_what_show_create_says() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let create = |kind: Kind, name: &str, trigger: bool| Query::Create { db: "shop".into(), kind, name: name.into(), trigger };
    let ((), _dir) = with_settings(|| {
        let fake = shop().answer(create(Kind::Tables, "customers", false), vec![vec![t("customers"), t("CREATE TABLE `customers` (\n  `id` int\n)")]]);
        assert_eq!(read_script(fake, "/prod/shop/Tables/customers/Create.sql"), "-- table `shop`.`customers`\nCREATE TABLE `customers` (\n  `id` int\n);\n");

        let fake = shop()
            .answer(object(Kind::Procedures, "refresh"), vec![vec![t("refresh")]])
            .answer(create(Kind::Procedures, "refresh", false), vec![vec![t("refresh"), t("STRICT_TRANS_TABLES"), t("CREATE PROCEDURE `refresh`()\nBEGIN\n  SELECT 1;\nEND")]]);
        assert_eq!(
            read_script(fake, "/prod/shop/Procedures/refresh.sql"),
            "-- procedure `shop`.`refresh`\nDELIMITER ;;\nCREATE PROCEDURE `refresh`()\nBEGIN\n  SELECT 1;\nEND;;\nDELIMITER ;\n"
        );

        // Not its definer: no definition.
        let fake = shop()
            .answer(object(Kind::Functions, "f"), vec![vec![t("f")]])
            .answer(create(Kind::Functions, "f", false), vec![vec![t("f"), t(""), Cell::Null]]);
        assert!(read_script(fake, "/prod/shop/Functions/f.sql").contains("can't be shown"));

        let fake = shop()
            .answer(Query::Trigger { db: "shop".into(), table: "customers".into(), name: "stamp".into() }, vec![vec![t("stamp")]])
            .answer(create(Kind::Tables, "stamp", true), vec![vec![t("stamp"), t(""), t("CREATE TRIGGER `stamp` BEFORE INSERT ON `customers` FOR EACH ROW SET NEW.at = NOW()")]]);
        let text = read_script(fake, "/prod/shop/Tables/customers/Triggers/stamp.sql");
        assert!(text.starts_with("-- trigger `shop`.`stamp`\nDELIMITER ;;\nCREATE TRIGGER"), "{text}");
    });
}

#[test]
fn a_databases_users_are_listed_and_scripted_with_their_grants() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let users = vec![
        vec![t("ann@%"), NO, t("this database"), t("SELECT, UPDATE")],
        vec![t("mysql.sys@localhost"), n(1), t("all databases"), t("TRIGGER")],
        vec![t("ops@10.0.0.0/255.0.0.0"), NO, t("all databases"), t("ALL PRIVILEGES")],
    ];
    let fake = shop().answer(Query::Objects { db: "shop".into(), kind: Kind::Users }, users);
    let ((responses, _), _dir) = with_settings(|| ask(fake, list("/prod/shop/Users")));
    assert_eq!(location(&responses).2.as_deref(), Some("users"));
    let found = items(&responses);
    assert_eq!(found[0], ("ann@%.sql".into(), false, vec![Value::Text("this database".into()), Value::Text("SELECT, UPDATE".into())]));
    assert_eq!(found[2].0, "ops@10.0.0.0\u{2215}255.0.0.0.sql");
    assert!(responses.iter().any(|r| matches!(r, Response::Items { items, .. } if items[1].hidden)), "the server's own accounts are hidden");

    let ((), _dir) = with_settings(|| {
        let fake = shop()
            .answer(object(Kind::Users, "ann@%"), vec![vec![t("ann@%")]])
            .answer(Query::CreateUser { user: "ann".into(), host: "%".into() }, vec![vec![t("CREATE USER `ann`@`%` IDENTIFIED WITH 'caching_sha2_password'")]])
            .answer(
                Query::Grants { user: "ann".into(), host: "%".into() },
                vec![vec![t("GRANT USAGE ON *.* TO `ann`@`%`")], vec![t("GRANT SELECT, UPDATE ON `shop`.* TO `ann`@`%`")]],
            );
        assert_eq!(
            read_script(fake, "/prod/shop/Users/ann@%.sql"),
            "-- user `ann`@`%`\nCREATE USER `ann`@`%` IDENTIFIED WITH 'caching_sha2_password';\nGRANT USAGE ON *.* TO `ann`@`%`;\nGRANT SELECT, UPDATE ON `shop`.* TO `ann`@`%`;\n"
        );
        // Without the privilege to see how it signs in: its grants still.
        let fake = shop()
            .answer(object(Kind::Users, "ann@%"), vec![vec![t("ann@%")]])
            .fail(Query::CreateUser { user: "ann".into(), host: "%".into() }, Failure::new("sql", "Access denied (error 1227)"))
            .answer(Query::Grants { user: "ann".into(), host: "%".into() }, vec![vec![t("GRANT USAGE ON *.* TO `ann`@`%`")]]);
        let text = read_script(fake, "/prod/shop/Users/ann@%.sql");
        assert!(text.contains("-- CREATE USER can't be shown: Access denied") && text.ends_with("GRANT USAGE ON *.* TO `ann`@`%`;\n"), "{text}");
    });
}

#[test]
fn saved_connections_are_reordered_renamed_and_deleted_at_the_top_only() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((), _dir) = with_settings(|| {
        let plugin = Arc::new(MySqlPlugin { server: Fake::default() });
        let renamed = ask_plugin(&plugin, Request::Rename { id: 4, path: String::new(), name: "Local".into(), to: "Laptop".into() });
        assert!(error(&renamed).is_none(), "{renamed:?}");
        let listed = ask_plugin(&plugin, list(""));
        assert_eq!(names(&listed), ["Laptop", "prod"]);
        let refused = ask_plugin(&plugin, Request::Rename { id: 5, path: "/prod".into(), name: "shop".into(), to: "x".into() });
        assert_eq!(error(&refused).map(|e| e.0), Some(Some(code::UNSUPPORTED.to_owned())));
    });
}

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

/// shop.customers with columns id (the primary key) and notes (longtext),
/// `rows` rows, in `engine`.
fn customers_rows(rows: usize, engine: &str) -> Fake {
    let table = || ("shop".to_owned(), "customers".to_owned());
    let index = vec![t("PRIMARY"), NO, t("BTREE"), t("primary key"), t("id"), t(""), n(1), t("`id`"), NO, NO, NO];
    let mut fake = shop()
        .answer(
            Query::GridColumns { db: table().0, table: table().1 },
            vec![vec![t("id"), t("int"), t("int"), NO], vec![t("notes"), t("longtext"), t("longtext"), n(1)]],
        )
        .answer(Query::Part { db: table().0, table: table().1, part: Part::Indexes }, vec![index])
        .answer(Query::TableInfo { db: table().0, table: table().1 }, vec![vec![n(rows as i64), t(engine)]])
        .answer(
            Query::Raw { sql: "SELECT `notes` FROM `shop`.`customers` WHERE `id` = ? LIMIT 1".into(), params: vec!["7".into()] },
            vec![vec![t("the whole note")]],
        );
    fake.stream_rows = (0..rows).map(|i| vec![t(&i.to_string()), t(&format!("note {i}")), n(6), n(6), t(&i.to_string())]).collect();
    fake
}

#[test]
fn a_tables_rows_are_read_as_far_as_asked_and_a_little_more() {
    use std::sync::atomic::Ordering;
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((), _dir) = with_settings(|| {
        let fake = customers_rows(30_000, "InnoDB");
        let sent = fake.sent.clone();
        let streamed = fake.streamed.clone();
        let plugin = Arc::new(MySqlPlugin { server: fake });
        let sink = xcmd_plugin_kit::capture();
        let (job, handle) = Job::detached(50);
        let open = Request::RowsOpen { id: 50, path: "/prod/shop/Tables/customers".into(), sort: vec![] };
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let session = runtime.spawn(plugin.clone().handle(open, job));

        let (columns, estimate, cells, note) = wait_for(&sink, "schema", |r| match r {
            Response::Schema { columns, rows_estimate, cells, note, .. } => Some((columns.clone(), *rows_estimate, *cells, note.clone())),
            _ => None,
        });
        assert_eq!(columns.iter().map(|c| (c.name.as_str(), c.kind.as_str(), c.key)).collect::<Vec<_>>(), [("id", "number", true), ("notes", "text", false)]);
        assert_eq!((estimate, cells, note), (Some(30_000), true, None));

        handle.command(Request::RowsFetch { id: 51, target: 50, offset: 100, limit: 3, to_end: false });
        let rows = wait_for(&sink, "rows", |r| match r {
            Response::Rows { id: 51, offset: 100, rows } => Some(rows.clone()),
            _ => None,
        });
        assert_eq!(rows[0], [RowValue::Int(100), RowValue::Text("note 100".into())]);
        // (The columns are sent before the query is run, the rows after.)
        assert_eq!(
            streamed.lock().unwrap()[0],
            "SELECT `id`, LEFT(`notes`, 1000), CHAR_LENGTH(`notes`), LENGTH(`notes`), `id` FROM `shop`.`customers`"
        );
        // Read ahead past it, then the server is kept waiting.
        let ahead = 103 + xcmd_plugin_kit::sql::grid::READ_AHEAD;
        wait_for(&sink, "read ahead", |r| matches!(r, Response::RowsStatus { read, .. } if *read == ahead).then_some(()));
        std::thread::sleep(std::time::Duration::from_millis(100));
        let read = sent.load(Ordering::Relaxed) as u64;
        assert!(read < ahead + 100, "the server was read to {read}, past what was wanted");

        // Its full value, by the row's key.
        handle.command(Request::Cell { id: 52, target: 50, row: 7, column: "notes".into() });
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
        handle.cancel();
        assert_eq!(runtime.block_on(session).unwrap().unwrap_err().code, code::CANCELLED);
    });
}

#[test]
fn a_myisam_table_says_it_locks_and_views_open_too() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let schema = |fake: Fake, path: &str| {
        let plugin = Arc::new(MySqlPlugin { server: fake });
        let sink = xcmd_plugin_kit::capture();
        let (job, handle) = Job::detached(50);
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let session = runtime.spawn(plugin.clone().handle(Request::RowsOpen { id: 50, path: path.into(), sort: vec![] }, job));
        let found = wait_for(&sink, "schema or error", |r| match r {
            Response::Schema { note, cells, .. } => Some(Ok((note.clone(), *cells))),
            Response::Error { message, .. } => Some(Err(message.clone())),
            _ => None,
        });
        handle.cancel();
        let _ = runtime.block_on(session);
        found
    };
    let ((), _dir) = with_settings(|| {
        let (note, _) = schema(customers_rows(5, "MyISAM"), "/prod/shop/Tables/customers").unwrap();
        assert!(note.unwrap().starts_with("MyISAM: writes wait"));
        // A view: no key (so no whole values), no estimate.
        let view = shop()
            .answer(object(Kind::Views, "active"), vec![vec![t("active")]])
            .answer(Query::GridColumns { db: "shop".into(), table: "active".into() }, vec![vec![t("id"), t("int"), t("int"), NO]]);
        assert_eq!(schema(view, "/prod/shop/Views/active").unwrap(), (None, false));
        let (refused, _) = ask(shop(), Request::RowsOpen { id: 50, path: "/prod/shop/Procedures/p.sql".into(), sort: vec![] });
        assert_eq!(error(&refused).map(|e| e.0), Some(Some(code::UNSUPPORTED.to_owned())));
    });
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
        let (top, plugin) = ask(shop(), list(""));
        assert_eq!(context(&top), Some((String::new(), None)));
        let db = context(&ask_plugin(&plugin, list("/prod/shop"))).unwrap();
        let tables = context(&ask_plugin(&plugin, list("/PROD/SHOP"))).unwrap();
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
fn the_console_runs_statements_follows_the_panel_and_is_followed() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((), _dir) = with_settings(|| {
        let mut fake = shop();
        let column = |name: &str, number: bool| ConsoleColumn { name: name.into(), number };
        fake.console = Arc::new(HashMap::from([
            (
                "select name, id from t".to_owned(),
                vec![Event::Columns(vec![column("name", false), column("id", true)]), Event::Row(vec![Some("Ann".into()), Some("7".into())]), Event::Row(vec![None, Some("12".into())]), Event::Set(2)],
            ),
            ("select x".to_owned(), vec![Event::Error { code: 1054, state: "42S22".into(), message: "Unknown column 'x' in 'field list'".into() }]),
            (
                "update t set a = 1".to_owned(),
                vec![
                    Event::Done { affected: 3, info: "Rows matched: 3  Changed: 3  Warnings: 1".into() },
                    Event::Warning { level: "Warning".into(), code: 1265, message: "Data truncated for column 'a' at row 2".into() },
                ],
            ),
            ("begin".to_owned(), vec![Event::Done { affected: 0, info: String::new() }, Event::Transaction(true)]),
            ("CREATE PROCEDURE p() BEGIN SELECT 1; END".to_owned(), vec![Event::Done { affected: 0, info: String::new() }]),
        ]));
        let ran = fake.ran.clone();
        let plugin = Arc::new(MySqlPlugin { server: fake });
        let sink = xcmd_plugin_kit::capture();
        let (job, handle) = Job::detached(80);
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let open = Request::ShellOpen { id: 80, path: "/prod/shop/Tables".into(), cols: 80, rows: 24 };
        let shell = runtime.spawn(plugin.clone().handle(open, job));
        let cwd = |path: &'static str| move |r: &Response| matches!(r, Response::ShellCwd { path: p, .. } if p == path).then_some(());
        let shown = |what: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !console_text(&sink).contains(what) {
                assert!(std::time::Instant::now() < deadline, "no {what:?} in {}", console_text(&sink));
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let ran_it = |sql: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !ran.lock().unwrap().iter().any(|s| s == sql) {
                assert!(std::time::Instant::now() < deadline, "{sql:?} not in {:?}", ran.lock().unwrap());
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };

        // In the panel's database, which it then reports.
        wait_for(&sink, "the first prompt", cwd("/prod/shop/Tables"));
        assert_eq!(ran.lock().unwrap()[0], "USE `shop`");
        shown("prod/shop> ");

        // At its ;: a table and how many rows.
        handle.command(typing(80, "select name, id from t;\r"));
        shown("2 rows in set (");
        let text = console_text(&sink);
        assert!(text.contains(" name │ id\n") && text.contains(" Ann  │  7\n") && text.contains(" NULL │ 12\n"), "{text}");

        // :out: the next result to a file, not the screen.
        handle.command(typing(80, ":out ~/names.csv\r"));
        shown("The next result goes to ");
        handle.command(typing(80, "select name, id from t;\r"));
        shown("2 rows written to ");
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap();
        let csv = std::fs::read_to_string(std::path::Path::new(&home).join("names.csv")).unwrap();
        assert_eq!(csv.lines().count(), 3, "{csv}");
        assert!(csv.contains("Ann"), "{csv}");

        // Without one, Enter waits for more; errors as mysql shows them.
        handle.command(typing(80, "select\r x;\r"));
        ran_it("select\n x");
        handle.command(typing(80, "select x;\r"));
        shown("ERROR 1054 (42S22): Unknown column 'x' in 'field list'");
        handle.command(typing(80, "update t set a = 1;\r"));
        shown("Query OK, 3 rows affected (");
        shown("Rows matched: 3  Changed: 3  Warnings: 1\nWarning (Code 1265): Data truncated for column 'a' at row 2");

        // A procedure runs at its END;, without DELIMITER.
        handle.command(typing(80, "CREATE PROCEDURE p() BEGIN SELECT 1; END;\r"));
        ran_it("CREATE PROCEDURE p() BEGIN SELECT 1; END");
        // DELIMITER as in the mysql client.
        handle.command(typing(80, "delimiter //\rselect 5; select 6//\rdelimiter ;\r"));
        ran_it("select 5; select 6");

        // USE moves the panel; a transaction shows in the prompt.
        handle.command(typing(80, "use archive;\r"));
        ran_it("use archive");
        handle.command(typing(80, "USE `archive`;\r"));
        wait_for(&sink, "the panel moved", cwd("/prod/archive"));
        handle.command(typing(80, "begin;\r"));
        shown("prod/archive*> ");

        // The panel moved: so does the console.
        handle.command(Request::ShellCd { id: 80, path: "/prod/shop/Views".into() });
        wait_for(&sink, "the console moved", cwd("/prod/shop/Views"));
        assert_eq!(ran.lock().unwrap().last().map(String::as_str), Some("USE `shop`"));

        // Ctrl+C stops a statement running.
        handle.command(typing(80, "select sleep(60);\r"));
        ran_it("select sleep(60)");
        handle.command(typing(80, "\x03"));
        shown("Stopped after ");

        // F5 runs it without a ;.
        handle.command(typing(80, "select 2\x1b[15~"));
        ran_it("select 2");

        // exit: warned first, with a transaction open.
        handle.command(typing(80, "exit\r"));
        shown("A transaction is open");
        handle.command(typing(80, "quit\r"));
        runtime.block_on(shell).unwrap().unwrap();
        assert!(sink.lock().unwrap().iter().any(|r| matches!(r, Response::Done { id: 80, .. })));
    });
}

/// Walks a real server when `XCMD_MYSQL_TEST` holds
/// `host[:port];user;password`: databases, a table's parts, its script and
/// rows.
#[test]
#[ignore]
fn real_server_can_be_walked() {
    let Ok(target) = std::env::var("XCMD_MYSQL_TEST") else { return };
    let mut parts = target.splitn(3, ';');
    let (server, user, password) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    let connection = crate::connection::Connection::new(server, user, "");
    let mysql = crate::server::MySql::with_lookup(Box::new(move |_| Ok(("prod".to_owned(), connection.clone()))));
    mysql.remember_password("prod", password);
    let plugin = Arc::new(MySqlPlugin { server: mysql });
    let _lock = xcmd_plugin_kit::capture_lock();
    let ((), _dir) = with_settings(|| {
        let databases = ask_plugin(&plugin, list("/prod"));
        assert!(error(&databases).is_none(), "{databases:?}");
        let names = names(&databases);
        assert!(names.iter().any(|n| n == "information_schema"), "{names:?}");
        for db in names.iter().filter(|n| *n != "performance_schema") {
            for kind in ["Tables", "Views", "Procedures", "Functions", "Events", "Users"] {
                let found = ask_plugin(&plugin, list(&format!("/prod/{db}/{kind}")));
                assert!(error(&found).is_none(), "{db}/{kind}: {found:?}");
                for item in self::names(&found).into_iter().take(3) {
                    let path = format!("/prod/{db}/{kind}/{item}");
                    if kind == "Tables" || kind == "Views" {
                        for part in ["Columns", "Keys", "Constraints", "Triggers", "Indexes"].iter().take(if kind == "Views" { 1 } else { 5 }) {
                            let found = ask_plugin(&plugin, list(&format!("{path}/{part}")));
                            assert!(error(&found).is_none(), "{path}/{part}: {found:?}");
                        }
                        let script = ask_plugin(&plugin, Request::Read { id: 9, path: format!("{path}/Create.sql"), offset: 0, length: 0, revision: None });
                        assert!(error(&script).is_none(), "{path}: {script:?}");
                    } else {
                        let script = ask_plugin(&plugin, Request::Read { id: 9, path, offset: 0, length: 0, revision: None });
                        assert!(error(&script).is_none(), "{script:?}");
                    }
                }
            }
        }
    });
}
