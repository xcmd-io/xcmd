//! What the plugin asks the server: one query per kind of folder, against
//! `information_schema`, and how the rows become items.
//!
//! Listing queries return rows of `name, hidden, values…`, the values being
//! those of the folder's layout's inline columns in order (a query may add
//! columns after them, which the grid uses). Times are sent as Unix
//! seconds, worked out on the server (`UNIX_TIMESTAMP`).
//!
//! Names are always bound as parameters (`?`), never written into the text.
//! Works with MySQL 5.7 and later and MariaDB 10.3 and later.

use std::future::Future;

use xcmd_plugin_kit::{Job, Result};
use xcmd_protocol::{ColumnDef, ColumnType, Entry, Kind as ItemKind, Layout, Value};

use crate::paths::{item_name, qualified, quoted_account, Kind, Part};

pub use xcmd_plugin_kit::sql::table::ConsoleColumn;

/// A value read from the server.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
}

impl Cell {
    pub fn text(&self) -> Option<&str> {
        match self {
            Cell::Text(t) => Some(t),
            _ => None,
        }
    }

    pub fn int(&self) -> Option<i64> {
        match self {
            Cell::Int(i) => Some(*i),
            Cell::Text(t) => t.trim().parse().ok(),
            _ => None,
        }
    }

    pub fn flag(&self) -> bool {
        self.int().is_some_and(|i| i != 0)
    }

    fn value(&self) -> Value {
        match self {
            Cell::Null => Value::Null,
            Cell::Int(i) => Value::Int(*i),
            Cell::Float(f) => Value::Float(*f),
            Cell::Text(t) => Value::Text(t.clone()),
        }
    }
}

pub type Rows = Vec<Vec<Cell>>;

/// Rows as a query sends them, read only as fast as they are taken: the
/// server waits while they aren't. Dropping it stops the query.
pub type RowStream = tokio::sync::mpsc::Receiver<Result<Vec<Cell>>>;

/// What a statement run in the console sends back, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A result set begins.
    Columns(Vec<ConsoleColumn>),
    /// A row of it, as text (None: NULL).
    Row(Vec<Option<String>>),
    /// The result set ended, after this many rows.
    Set(u64),
    /// A statement without rows ended: rows affected, and the server's
    /// note (`Rows matched: 1  Changed: 1  Warnings: 0`).
    Done { affected: u64, info: String },
    /// A warning or note (`SHOW WARNINGS`).
    Warning { level: String, code: u32, message: String },
    /// An error; the statement ended.
    Error { code: u16, state: String, message: String },
    /// The current database is now this one (`USE`; empty: none).
    Database(String),
    /// A transaction is open (true) or not.
    Transaction(bool),
}

/// How a statement ended (its errors are events).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ran {
    Done,
    /// Stopped (Ctrl+C), and killed on the server.
    Stopped,
}

/// A connection of the console's own: its temporary tables, variables and
/// transactions last as long as it does.
pub trait Session: Send + 'static {
    /// Runs statement `sql`, sending what comes back to `events`, until it
    /// ends or `stop` turns true (then kills it on the server). An error is
    /// a failure of the connection, which can't be used any more.
    fn run(&mut self, sql: &str, events: &tokio::sync::mpsc::Sender<Event>, stop: &mut tokio::sync::watch::Receiver<bool>) -> impl Future<Output = Result<Ran>> + Send;
}

/// Runs queries: MySQL or MariaDB, or a fake in tests.
pub trait Server: Send + Sync + 'static {
    type Session: Session;

    /// Opens a connection of the console's own to `conn`; may ask to sign
    /// in through `job`'s forms.
    fn session(&self, job: &mut Job, conn: &str) -> impl Future<Output = Result<Self::Session>> + Send;

    /// Runs `query` on connection `conn`; may ask to sign in through
    /// `job`'s forms.
    fn query(&self, job: &mut Job, conn: &str, query: &Query) -> impl Future<Output = Result<Rows>> + Send;

    /// Runs `sql` on a connection of its own, kept for it, and streams its
    /// rows (all of them text, or NULL).
    fn stream(&self, job: &mut Job, conn: &str, sql: String) -> impl Future<Output = Result<RowStream>> + Send;

    /// Forgets what it keeps of connection `conn` (renamed, removed).
    fn forget(&self, conn: &str) -> impl Future<Output = ()> + Send;
}

/// What is asked. `Debug` names it for the fake server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    /// The databases.
    Databases,
    /// A database's name as the server has it.
    Database { name: String },
    /// The bytes a database's tables take.
    DatabaseSize { db: String },
    /// The objects of a kind.
    Objects { db: String, kind: Kind },
    /// One object's name as the server has it.
    Object { db: String, kind: Kind, name: String },
    /// A part of table or view `table`.
    Part { db: String, table: String, part: Part },
    /// The CHECK constraints of `table`, as MySQL keeps them (`Part`
    /// asks as MariaDB does).
    ChecksMysql { db: String, table: String },
    /// A trigger of `table`, its name as the server has it.
    Trigger { db: String, table: String, name: String },
    /// `SHOW CREATE` of an object (`trigger`: a trigger, not `kind`'s).
    Create { db: String, kind: Kind, name: String, trigger: bool },
    /// The columns of a table or view, for reading its rows: name, data
    /// type, type as written, nullable.
    GridColumns { db: String, table: String },
    /// About how many rows a table has, and its engine.
    TableInfo { db: String, table: String },
    /// An account's `CREATE USER`, and its `GRANT`s.
    CreateUser { user: String, host: String },
    Grants { user: String, host: String },
    /// Generated SQL (a row's full value).
    Raw { sql: String, params: Vec<String> },
}

/// `UNIX_TIMESTAMP(expr)` as a whole number.
fn unix(expr: &str) -> String {
    format!("CAST(UNIX_TIMESTAMP({expr}) AS SIGNED)")
}

/// The system databases: hidden, as hidden files are.
const SYSTEM: &str = "('information_schema', 'performance_schema', 'mysql', 'sys')";

const TABLE_TYPES: &str = "('BASE TABLE', 'SYSTEM VERSIONED')";
const VIEW_TYPES: &str = "('VIEW', 'SYSTEM VIEW')";

impl Query {
    /// Its SQL, and the values of its parameters (`?`), in order.
    pub fn sql(&self) -> (String, Vec<String>) {
        let p = |values: &[&String]| values.iter().map(|v| (*v).clone()).collect::<Vec<String>>();
        match self {
            Query::Databases => (
                format!(
                    "SELECT SCHEMA_NAME, SCHEMA_NAME IN {SYSTEM}, DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME \
FROM information_schema.SCHEMATA ORDER BY SCHEMA_NAME"
                ),
                Vec::new(),
            ),
            Query::Database { name } => ("SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?".into(), p(&[name])),
            Query::DatabaseSize { db } => (
                "SELECT CAST(SUM(DATA_LENGTH + INDEX_LENGTH) AS SIGNED) FROM information_schema.TABLES WHERE TABLE_SCHEMA = ?".into(),
                p(&[db]),
            ),
            Query::Objects { db, kind: Kind::Users } => (objects(Kind::Users), p(&[db, db, db])),
            Query::Objects { db, kind } => (objects(*kind), p(&[db])),
            Query::Object { db, kind, name } => {
                let sql = match kind {
                    Kind::Tables => format!(
                        "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND TABLE_TYPE IN {TABLE_TYPES}"
                    ),
                    Kind::Views => format!(
                        "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND TABLE_TYPE IN {VIEW_TYPES}"
                    ),
                    Kind::Procedures | Kind::Functions => format!(
                        "SELECT ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ? AND ROUTINE_NAME = ? AND ROUTINE_TYPE = '{}'",
                        if *kind == Kind::Procedures { "PROCEDURE" } else { "FUNCTION" }
                    ),
                    Kind::Events => "SELECT EVENT_NAME FROM information_schema.EVENTS WHERE EVENT_SCHEMA = ? AND EVENT_NAME = ?".into(),
                    // (Found among the database's users, see `objects`.)
                    Kind::Users => format!("SELECT u.name FROM ({}) u WHERE u.name = ?", objects(Kind::Users)),
                };
                match kind {
                    Kind::Users => (sql, p(&[db, db, db, name])),
                    _ => (sql, p(&[db, name])),
                }
            }
            Query::Part { db, table, part } => (part_sql(*part), p(&[db, table])),
            Query::ChecksMysql { db, table } => (
                "SELECT cc.CONSTRAINT_NAME, 0, 'CHECK', cc.CHECK_CLAUSE FROM information_schema.TABLE_CONSTRAINTS tc \
JOIN information_schema.CHECK_CONSTRAINTS cc ON cc.CONSTRAINT_SCHEMA = tc.CONSTRAINT_SCHEMA AND cc.CONSTRAINT_NAME = tc.CONSTRAINT_NAME \
WHERE tc.TABLE_SCHEMA = ? AND tc.TABLE_NAME = ? AND tc.CONSTRAINT_TYPE = 'CHECK' ORDER BY cc.CONSTRAINT_NAME"
                    .into(),
                p(&[db, table]),
            ),
            Query::Trigger { db, table, name } => (
                "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA = ? AND EVENT_OBJECT_TABLE = ? AND TRIGGER_NAME = ?"
                    .into(),
                p(&[db, table, name]),
            ),
            // SHOW can't take parameters: the names are quoted instead.
            Query::Create { db, kind, name, trigger } => {
                let keyword = if *trigger { "TRIGGER" } else { kind.keyword() };
                (format!("SHOW CREATE {keyword} {}", qualified(db, name)), Vec::new())
            }
            Query::GridColumns { db, table } => (
                "SELECT COLUMN_NAME, DATA_TYPE, COLUMN_TYPE, IS_NULLABLE = 'YES' FROM information_schema.COLUMNS \
WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION"
                    .into(),
                p(&[db, table]),
            ),
            Query::TableInfo { db, table } => (
                "SELECT CAST(TABLE_ROWS AS SIGNED), ENGINE FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?".into(),
                p(&[db, table]),
            ),
            Query::CreateUser { user, host } => (format!("SHOW CREATE USER {}", quoted_account(user, host)), Vec::new()),
            Query::Grants { user, host } => (format!("SHOW GRANTS FOR {}", quoted_account(user, host)), Vec::new()),
            Query::Raw { sql, params } => (sql.clone(), params.clone()),
        }
    }
}

/// The objects of `kind` in database `?`: `name, hidden`, then their
/// layout's values.
fn objects(kind: Kind) -> String {
    match kind {
        Kind::Tables => format!(
            "SELECT TABLE_NAME, 0, CAST(TABLE_ROWS AS SIGNED), CAST(DATA_LENGTH + INDEX_LENGTH AS SIGNED), ENGINE, {}, {}, TABLE_COMMENT \
FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_TYPE IN {TABLE_TYPES} ORDER BY TABLE_NAME",
            unix("CREATE_TIME"),
            unix("UPDATE_TIME"),
        ),
        Kind::Views => format!(
            "SELECT t.TABLE_NAME, 0, v.IS_UPDATABLE, v.DEFINER, v.SECURITY_TYPE FROM information_schema.TABLES t \
LEFT JOIN information_schema.VIEWS v ON v.TABLE_SCHEMA = t.TABLE_SCHEMA AND v.TABLE_NAME = t.TABLE_NAME \
WHERE t.TABLE_SCHEMA = ? AND t.TABLE_TYPE IN {VIEW_TYPES} ORDER BY t.TABLE_NAME"
        ),
        Kind::Procedures => format!(
            "SELECT ROUTINE_NAME, 0, DEFINER, {}, {} FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ? AND ROUTINE_TYPE = 'PROCEDURE' \
ORDER BY ROUTINE_NAME",
            unix("CREATED"),
            unix("LAST_ALTERED"),
        ),
        Kind::Functions => format!(
            "SELECT ROUTINE_NAME, 0, DTD_IDENTIFIER, DEFINER, {}, {} FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ? \
AND ROUTINE_TYPE = 'FUNCTION' ORDER BY ROUTINE_NAME",
            unix("CREATED"),
            unix("LAST_ALTERED"),
        ),
        Kind::Events => format!(
            "SELECT EVENT_NAME, 0, CASE WHEN EVENT_TYPE = 'RECURRING' THEN CONCAT('every ', INTERVAL_VALUE, ' ', LOWER(INTERVAL_FIELD)) \
ELSE CONCAT('at ', EXECUTE_AT) END, STATUS, {}, {}, {} FROM information_schema.EVENTS WHERE EVENT_SCHEMA = ? ORDER BY EVENT_NAME",
            unix("LAST_EXECUTED"),
            unix("CREATED"),
            unix("LAST_ALTERED"),
        ),
        // Who has privileges here: on the database, on some of its tables
        // or columns, or on every database (but USAGE, which is none), as
        // far as this account may see. Accounts the server keeps for
        // itself (mysql.sys, mariadb.sys…) are hidden.
        Kind::Users => "SELECT g.name, MAX(g.name LIKE 'mysql.%' OR g.name LIKE 'mariadb.sys@%'), SUBSTRING(MIN(g.scope), 3), \
GROUP_CONCAT(DISTINCT g.privilege ORDER BY g.privilege SEPARATOR ', ') FROM (\
SELECT REPLACE(GRANTEE, '''', '') AS name, '2 this database' AS scope, PRIVILEGE_TYPE AS privilege FROM information_schema.SCHEMA_PRIVILEGES WHERE TABLE_SCHEMA = ? \
UNION ALL SELECT REPLACE(GRANTEE, '''', ''), '3 some tables', PRIVILEGE_TYPE FROM information_schema.TABLE_PRIVILEGES WHERE TABLE_SCHEMA = ? \
UNION ALL SELECT REPLACE(GRANTEE, '''', ''), '3 some tables', PRIVILEGE_TYPE FROM information_schema.COLUMN_PRIVILEGES WHERE TABLE_SCHEMA = ? \
UNION ALL SELECT REPLACE(GRANTEE, '''', ''), '1 all databases', PRIVILEGE_TYPE FROM information_schema.USER_PRIVILEGES WHERE PRIVILEGE_TYPE <> 'USAGE'\
) g GROUP BY g.name ORDER BY g.name"
            .into(),
    }
}

/// A part of table `?`.`?`: `name, hidden`, the layout's values, then what
/// the grid needs.
fn part_sql(part: Part) -> String {
    match part {
        Part::Columns => "SELECT COLUMN_NAME, 0, CAST(ORDINAL_POSITION AS SIGNED), COLUMN_TYPE, \
CASE WHEN IS_NULLABLE = 'YES' THEN 'NULL' ELSE 'NOT NULL' END, COLUMN_DEFAULT, EXTRA, COLLATION_NAME, COLUMN_COMMENT \
FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION"
            .into(),
        // Each key's columns, and what a foreign key refers to (its table
        // in another database with that database's name).
        Part::Keys => "SELECT tc.CONSTRAINT_NAME, 0, tc.CONSTRAINT_TYPE, \
(SELECT GROUP_CONCAT(k.COLUMN_NAME ORDER BY k.ORDINAL_POSITION SEPARATOR ', ') FROM information_schema.KEY_COLUMN_USAGE k \
WHERE k.CONSTRAINT_SCHEMA = tc.CONSTRAINT_SCHEMA AND k.TABLE_NAME = tc.TABLE_NAME AND k.CONSTRAINT_NAME = tc.CONSTRAINT_NAME), \
CASE WHEN tc.CONSTRAINT_TYPE = 'FOREIGN KEY' THEN (SELECT CONCAT(IF(MAX(k.REFERENCED_TABLE_SCHEMA) <> tc.TABLE_SCHEMA, \
CONCAT(MAX(k.REFERENCED_TABLE_SCHEMA), '.'), ''), MAX(k.REFERENCED_TABLE_NAME), ' (', \
GROUP_CONCAT(k.REFERENCED_COLUMN_NAME ORDER BY k.ORDINAL_POSITION SEPARATOR ', '), ')') FROM information_schema.KEY_COLUMN_USAGE k \
WHERE k.CONSTRAINT_SCHEMA = tc.CONSTRAINT_SCHEMA AND k.TABLE_NAME = tc.TABLE_NAME AND k.CONSTRAINT_NAME = tc.CONSTRAINT_NAME) END, \
rc.UPDATE_RULE, rc.DELETE_RULE \
FROM information_schema.TABLE_CONSTRAINTS tc LEFT JOIN information_schema.REFERENTIAL_CONSTRAINTS rc \
ON rc.CONSTRAINT_SCHEMA = tc.CONSTRAINT_SCHEMA AND rc.TABLE_NAME = tc.TABLE_NAME AND rc.CONSTRAINT_NAME = tc.CONSTRAINT_NAME \
WHERE tc.TABLE_SCHEMA = ? AND tc.TABLE_NAME = ? AND tc.CONSTRAINT_TYPE IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY') \
ORDER BY tc.CONSTRAINT_TYPE <> 'PRIMARY KEY', tc.CONSTRAINT_TYPE, tc.CONSTRAINT_NAME"
            .into(),
        // Then: unique, the columns quoted, whether any is nullable, a
        // prefix (`name(10)`) or an expression (MySQL 8's functional
        // indexes): what decides whether the grid can find rows by it.
        Part::Indexes => "SELECT INDEX_NAME, 0, MAX(INDEX_TYPE), \
CASE WHEN MAX(NON_UNIQUE) = 0 THEN CASE WHEN INDEX_NAME = 'PRIMARY' THEN 'primary key' ELSE 'unique' END ELSE '' END, \
GROUP_CONCAT(CONCAT(COALESCE(COLUMN_NAME, '(expression)'), IF(SUB_PART IS NULL, '', CONCAT('(', SUB_PART, ')')), \
IF(COLLATION = 'D', ' DESC', '')) ORDER BY SEQ_IN_INDEX SEPARATOR ', '), MAX(INDEX_COMMENT), \
MAX(NON_UNIQUE) = 0, GROUP_CONCAT(CONCAT('`', REPLACE(COLUMN_NAME, '`', '``'), '`') ORDER BY SEQ_IN_INDEX SEPARATOR ','), \
MAX(NULLABLE = 'YES'), MAX(SUB_PART IS NOT NULL), MAX(COLUMN_NAME IS NULL) \
FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? GROUP BY INDEX_NAME \
ORDER BY INDEX_NAME <> 'PRIMARY', INDEX_NAME"
            .into(),
        // As MariaDB keeps them (and MySQL 8.0.16 and later, but there
        // without TABLE_NAME: see `Query::ChecksMysql`).
        Part::Constraints => "SELECT CONSTRAINT_NAME, 0, 'CHECK', CHECK_CLAUSE FROM information_schema.CHECK_CONSTRAINTS \
WHERE CONSTRAINT_SCHEMA = ? AND TABLE_NAME = ? ORDER BY CONSTRAINT_NAME"
            .into(),
        Part::Triggers => format!(
            "SELECT TRIGGER_NAME, 0, CONCAT(ACTION_TIMING, ' ', EVENT_MANIPULATION), {} FROM information_schema.TRIGGERS \
WHERE EVENT_OBJECT_SCHEMA = ? AND EVENT_OBJECT_TABLE = ? ORDER BY ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORDER",
            unix("CREATED")
        ),
    }
}

// --------------------------------------------------------------- layouts --

fn name() -> ColumnDef {
    ColumnDef::new("name", "Name", ColumnType::Name)
}

/// A text column: as wide as its values (no width set).
fn text(key: &str, label: &str) -> ColumnDef {
    ColumnDef::new(key, label, ColumnType::Text)
}

fn time(key: &str, label: &str) -> ColumnDef {
    ColumnDef::new(key, label, ColumnType::DateTime)
}

/// A text column that can hold long values: `width` wide, not as wide as
/// its longest value.
fn long(key: &str, label: &str, width: f32) -> ColumnDef {
    ColumnDef { width: Some(width), ..text(key, label) }
}

/// `column`, not shown until the user turns it on.
fn off(column: ColumnDef) -> ColumnDef {
    ColumnDef { visible: false, ..column }
}

/// The top level's columns: the saved connections'.
pub fn root_columns() -> Vec<ColumnDef> {
    vec![name(), text("server", "Server"), text("user", "User"), text("database", "Database")]
}

pub const DATABASES: &str = "databases";
/// A database's folder: its kinds of objects.
pub const DATABASE: &str = "database";
/// A table's folder: its parts, and its script.
pub const OBJECT: &str = "object";
/// A view's.
pub const VIEW: &str = "view";
/// The column of how many objects a folder holds (in `DATABASE`, `OBJECT`
/// and `VIEW`).
pub const COUNT: &str = "count";
/// A database's size (in `DATABASES`), looked up for those on screen.
pub const SIZE: &str = "size";

/// Every layout, by key: databases, each kind's objects, each part's
/// items; each with the icon of its items.
pub fn layouts() -> Vec<Layout> {
    use xcmd_protocol::item_icon as icon;
    // Tables and views can be viewed as tables (F3).
    let layout = |key: &str, label: &str, item: &str, columns: Vec<ColumnDef>| Layout {
        key: key.into(),
        label: label.into(),
        columns,
        rows: matches!(key, "tables" | "views"),
        icon: Some(item.into()),
        folder_icon: (key == DATABASES).then(|| icon::SERVER.into()),
        ordered: false,
    };
    // A database's kinds of objects, and a table's parts: folders in the
    // order Workbench shows them, not by name; with how many objects each
    // holds (looked up for folders on screen, after they are listed).
    let count = || ColumnDef { lazy: true, folders: true, ..ColumnDef::new(COUNT, "Count", ColumnType::Number) };
    let ordered = |key: &str, label: &str, itself: &str, columns: Vec<ColumnDef>| Layout {
        key: key.into(),
        label: label.into(),
        columns,
        rows: false,
        icon: None,
        folder_icon: Some(itself.into()),
        ordered: true,
    };
    let ext = || ColumnDef::new("ext", "Ext", ColumnType::Ext);
    vec![
        layout(
            DATABASES,
            "Databases",
            icon::DATABASE,
            vec![
                name(),
                // Adding up a database's tables can take a while (MySQL 5.7
                // and MariaDB open each): only for those on screen.
                ColumnDef { lazy: true, folders: true, ..ColumnDef::new(SIZE, "Size", ColumnType::Size) },
                text("charset", "Character set"),
                off(text("collation", "Collation")),
            ],
        ),
        layout(
            "tables",
            "Tables",
            icon::TABLE,
            vec![
                name(),
                ColumnDef::new("rows", "Rows", ColumnType::Number),
                ColumnDef::new("size", "Size", ColumnType::Size),
                text("engine", "Engine"),
                off(time("created", "Created")),
                time("modified", "Modified"),
                off(long("comment", "Comment", 160.0)),
            ],
        ),
        layout("views", "Views", icon::VIEW, vec![name(), text("updatable", "Updatable"), text("definer", "Definer"), off(text("security", "Security"))]),
        layout(
            "procedures",
            "Procedures",
            icon::PROCEDURE,
            vec![name(), ext(), text("definer", "Definer"), off(time("created", "Created")), time("modified", "Modified")],
        ),
        layout(
            "functions",
            "Functions",
            icon::FUNCTION,
            vec![name(), ext(), text("returns", "Returns"), text("definer", "Definer"), off(time("created", "Created")), time("modified", "Modified")],
        ),
        layout(
            "events",
            "Events",
            icon::PROCEDURE,
            vec![
                name(),
                ext(),
                text("schedule", "Schedule"),
                text("status", "Status"),
                time("last_run", "Last run"),
                off(time("created", "Created")),
                off(time("modified", "Modified")),
            ],
        ),
        layout("users", "Users", icon::USER, vec![name(), ext(), text("access", "Privileges in"), long("privileges", "Privileges", 260.0)]),
        layout("triggers", "Triggers", icon::TRIGGER, vec![name(), ext(), text("fires", "Fires"), off(time("created", "Created"))]),
        layout(
            "columns",
            "Table columns",
            icon::COLUMN,
            vec![
                name(),
                ColumnDef { width: Some(36.0), ..ColumnDef::new("position", "#", ColumnType::Number) },
                text("type", "Type"),
                text("null", "Null"),
                long("default", "Default", 120.0),
                long("extra", "Extra", 140.0),
                off(text("collation", "Collation")),
                off(long("comment", "Comment", 160.0)),
            ],
        ),
        layout(
            "keys",
            "Keys",
            icon::KEY,
            vec![
                name(),
                text("type", "Type"),
                long("columns", "Columns", 140.0),
                long("references", "References", 180.0),
                off(text("on_update", "On update")),
                off(text("on_delete", "On delete")),
            ],
        ),
        layout(
            "indexes",
            "Indexes",
            icon::INDEX,
            vec![name(), text("type", "Type"), text("unique", "Unique"), long("columns", "Columns", 160.0), off(long("comment", "Comment", 160.0))],
        ),
        layout("constraints", "Constraints", icon::CONSTRAINT, vec![name(), text("type", "Type"), long("definition", "Definition", 220.0)]),
        ordered(DATABASE, "Database", icon::DATABASE, vec![name(), count()]),
        // (Its script is a `.sql` file, shown as the others are.)
        ordered(OBJECT, "Table", icon::TABLE, vec![name(), ext(), count()]),
        ordered(VIEW, "View", icon::VIEW, vec![name(), ext(), count()]),
    ]
}

/// The layout of a kind's folder.
pub fn kind_layout(kind: Kind) -> &'static str {
    match kind {
        Kind::Tables => "tables",
        Kind::Views => "views",
        Kind::Procedures => "procedures",
        Kind::Functions => "functions",
        Kind::Events => "events",
        Kind::Users => "users",
    }
}

/// The layout of a table's or view's folder.
pub fn object_layout(kind: Kind) -> &'static str {
    if kind == Kind::Views { VIEW } else { OBJECT }
}

/// The layout of a part's folder.
pub fn part_layout(part: Part) -> &'static str {
    match part {
        Part::Columns => "columns",
        Part::Keys => "keys",
        Part::Indexes => "indexes",
        Part::Constraints => "constraints",
        Part::Triggers => "triggers",
    }
}

/// How many values the rows of `layout` carry (its inline columns).
fn inline_count(layout: &str) -> usize {
    layouts().into_iter().find(|l| l.key == layout).map_or(0, |l| l.columns.iter().filter(|c| c.is_inline()).count())
}

/// Items from listing rows (`name, hidden, values…`) of a folder of layout
/// `layout`: folders (`dirs`), or files named `name` + `ext`.
pub fn entries(rows: &Rows, layout: &str, dirs: bool, ext: &str) -> Vec<Entry> {
    let n = inline_count(layout);
    rows.iter()
        .filter_map(|row| {
            let shown = item_name(row.first()?.text()?);
            Some(Entry {
                name: if dirs { shown } else { format!("{shown}{ext}") },
                kind: if dirs { ItemKind::Dir } else { ItemKind::File },
                hidden: row.get(1).is_some_and(Cell::flag),
                link: false,
                values: row.iter().skip(2).take(n).map(Cell::value).collect(),
            })
        })
        .collect()
}

/// The name a lookup found (its first column): the one written the same,
/// else the first (the server compared without letter case).
pub fn found(rows: &Rows, name: &str) -> Option<String> {
    let names: Vec<&str> = rows.iter().filter_map(|r| r.first()?.text()).collect();
    names.iter().find(|n| **n == name).or(names.first()).map(|n| (*n).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_layout_has_a_name_column_first() {
        for layout in layouts() {
            assert_eq!(layout.columns[0].kind, ColumnType::Name, "{}", layout.key);
        }
        for kind in Kind::ALL {
            assert!(layouts().iter().any(|l| l.key == kind_layout(kind)), "{kind:?}");
        }
        // The users' query: three parameters for the database, then the name.
        let (sql, params) = Query::Object { db: "shop".into(), kind: Kind::Users, name: "ann@%".into() }.sql();
        assert_eq!(sql.matches('?').count(), 4);
        assert_eq!(params, ["shop", "shop", "shop", "ann@%"]);
        assert_eq!(Query::Grants { user: "a`b".into(), host: "%".into() }.sql().0, "SHOW GRANTS FOR `a``b`@`%`");
        for part in [Part::Columns, Part::Keys, Part::Indexes, Part::Constraints, Part::Triggers] {
            assert!(layouts().iter().any(|l| l.key == part_layout(part)), "{part:?}");
        }
    }

    #[test]
    fn folders_that_are_objects_say_which() {
        let layouts = layouts();
        let itself = |key: &str| layouts.iter().find(|l| l.key == key).unwrap().folder_icon.as_deref();
        assert_eq!(itself(DATABASES), Some("server"));
        assert_eq!(itself(DATABASE), Some("database"));
        assert_eq!(itself(object_layout(Kind::Tables)), Some("table"));
        assert_eq!(itself(object_layout(Kind::Views)), Some("view"));
        // Tables, Columns…: groups of objects.
        assert_eq!(itself(kind_layout(Kind::Tables)), None);
    }

    #[test]
    fn rows_become_items_with_their_layouts_values() {
        let t = |s: &str| Cell::Text(s.into());
        let rows = vec![
            vec![t("customers"), Cell::Int(0), Cell::Int(12), Cell::Int(16384), t("InnoDB"), Cell::Null, Cell::Int(1), t("")],
            vec![t("a/b"), Cell::Int(1), Cell::Null],
        ];
        let items = entries(&rows, "tables", true, "");
        assert_eq!(items[0].name, "customers");
        assert_eq!(items[0].values, [Value::Int(12), Value::Int(16384), Value::Text("InnoDB".into()), Value::Null, Value::Int(1), Value::Text(String::new())]);
        assert_eq!(items[1].name, "a\u{2215}b");
        assert!(items[1].hidden);
        // Columns after the layout's (for the grid) aren't values.
        let rows = vec![vec![t("PRIMARY"), Cell::Int(0), t("BTREE"), t("primary key"), t("id"), t(""), Cell::Int(1), t("`id`")]];
        assert_eq!(entries(&rows, "indexes", false, "")[0].values.len(), 4);
        assert_eq!(found(&vec![vec![t("Shop")], vec![t("shop")]], "shop").as_deref(), Some("shop"));
        assert_eq!(found(&vec![vec![t("Shop")]], "shop").as_deref(), Some("Shop"));
    }

    #[test]
    fn names_are_parameters_and_show_create_quotes_them() {
        let (sql, params) = Query::Object { db: "shop".into(), kind: Kind::Tables, name: "customers".into() }.sql();
        assert!(sql.contains("TABLE_SCHEMA = ? AND TABLE_NAME = ?") && !sql.contains("customers"));
        assert_eq!(params, ["shop", "customers"]);
        let (sql, params) = Query::Create { db: "shop".into(), kind: Kind::Procedures, name: "odd`name".into(), trigger: false }.sql();
        assert_eq!(sql, "SHOW CREATE PROCEDURE `shop`.`odd``name`");
        assert!(params.is_empty());
        let (sql, _) = Query::Create { db: "shop".into(), kind: Kind::Tables, name: "before_insert".into(), trigger: true }.sql();
        assert!(sql.starts_with("SHOW CREATE TRIGGER "));
        for part in [Part::Columns, Part::Keys, Part::Indexes, Part::Constraints, Part::Triggers] {
            let (sql, params) = Query::Part { db: "d".into(), table: "t".into(), part }.sql();
            assert_eq!(sql.matches('?').count(), 2, "{part:?}");
            assert_eq!(params, ["d", "t"]);
        }
    }
}
