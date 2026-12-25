//! What the plugin asks SQL Server: one query per kind of folder, against
//! the catalog views (`sys.*`), and how the rows become items.
//!
//! Listing queries return rows of `schema, name, hidden, values…`, the
//! values being those of the folder's layout's inline columns in order (a
//! query may add columns after them, which scripts use). Times are sent
//! as Unix seconds, worked out on the server from its local time.
//!
//! Needs SQL Server 2017 or later (STRING_AGG), or Azure SQL.

use std::future::Future;

use xcmd_plugin_kit::{Job, Result};
use xcmd_protocol::{ColumnDef, ColumnType, Entry, Kind as ItemKind, Layout, Value};

use crate::paths::{item_name, Kind, ObjName, Part};

/// A value read from SQL Server (queries cast to these).
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Bool(bool),
}

impl Cell {
    pub fn text(&self) -> Option<&str> {
        match self {
            Cell::Text(t) => Some(t),
            _ => None,
        }
    }

    pub fn int(&self) -> Option<i64> {
        match *self {
            Cell::Int(i) => Some(i),
            Cell::Bool(b) => Some(b as i64),
            _ => None,
        }
    }

    pub fn flag(&self) -> bool {
        matches!(*self, Cell::Bool(true) | Cell::Int(1..))
    }

    fn value(&self) -> Value {
        match self {
            Cell::Null => Value::Null,
            Cell::Int(i) => Value::Int(*i),
            Cell::Float(f) => Value::Float(*f),
            Cell::Text(t) => Value::Text(t.clone()),
            Cell::Bool(b) => Value::Text(if *b { "yes" } else { "" }.into()),
        }
    }
}

pub type Rows = Vec<Vec<Cell>>;

/// Rows as a query sends them, read only as fast as they are taken: the
/// server waits while they aren't. Dropping it stops the query.
pub type RowStream = tokio::sync::mpsc::Receiver<Result<Vec<Cell>>>;

pub use xcmd_plugin_kit::sql::table::ConsoleColumn;

/// What a batch run in the console sends back, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A result set begins.
    Columns(Vec<ConsoleColumn>),
    /// A row of it, as text (None: NULL).
    Row(Vec<Option<String>>),
    /// `PRINT`, `RAISERROR` of severity 10 or less.
    Message(String),
    /// An error; the batch may go on after it.
    Error { number: u32, class: u8, state: u8, line: u32, procedure: String, message: String },
    /// A statement affected (or returned) this many rows.
    Count(u64),
    /// The current database is now this one (`USE`).
    Database(String),
    /// A transaction began (true) or ended.
    Transaction(bool),
}

/// How a batch ended (its errors are events).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ran {
    Done,
    /// Stopped (Ctrl+C), and cancelled on the server.
    Stopped,
}

/// A connection of the console's own: its temp tables, `SET` options and
/// transactions last as long as it does.
pub trait Session: Send + 'static {
    /// Runs batch `sql`, sending what comes back to `events`, until it
    /// ends or `stop` turns true (then cancels it on the server). An error
    /// is a failure of the connection, which can't be used any more.
    fn run(&mut self, sql: &str, events: &tokio::sync::mpsc::Sender<Event>, stop: &mut tokio::sync::watch::Receiver<bool>) -> impl Future<Output = Result<Ran>> + Send;
}

/// Runs queries: SQL Server, or a fake in tests.
pub trait Server: Send + Sync + 'static {
    type Session: Session;

    /// Opens a connection of the console's own to `conn`; may ask to sign
    /// in through `job`'s forms.
    fn session(&self, job: &mut Job, conn: &str) -> impl Future<Output = Result<Self::Session>> + Send;

    /// Runs `query` on connection `conn`, in database `db` (for queries
    /// about one); may ask to sign in through `job`'s forms.
    fn query(&self, job: &mut Job, conn: &str, db: Option<&str>, query: &Query) -> impl Future<Output = Result<Rows>> + Send;

    /// Runs `sql` in database `db` on a connection of its own, kept for it,
    /// and streams its rows.
    fn stream(&self, job: &mut Job, conn: &str, db: &str, sql: String) -> impl Future<Output = Result<RowStream>> + Send;

    /// Forgets what it keeps of connection `conn` (renamed, removed).
    fn forget(&self, conn: &str) -> impl Future<Output = ()> + Send;
}

/// What is asked. `Debug` names it for the fake server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    /// The databases; `sizes`: with their files' sizes (not in Azure SQL
    /// Database, which has no `sys.master_files`).
    Databases { sizes: bool },
    /// A database's name as the server has it.
    Database { name: String },
    /// The objects of a kind.
    Objects { kind: Kind },
    /// One object: `id, schema, name` as the server has them.
    Object { kind: Kind, name: ObjName },
    /// A part of table or view `id`.
    Part { part: Part, id: i64 },
    /// A trigger of table or view `parent`: `id, schema, name`.
    Trigger { parent: i64, name: String },
    /// A module's definition (procedure, function, view, trigger).
    Definition { id: i64 },
    /// What a synonym stands for.
    Synonym { id: i64 },
    /// A user-defined type: its base type, nullability, and table.
    Type { id: i64 },
    /// A schema's owner.
    Schema { id: i64 },
    /// A user: type, login, default schema, authentication.
    User { id: i64 },
    /// The columns of table or view `id`, for reading its rows: name, type
    /// as the server keeps it (the base of alias types), as written,
    /// nullable, max length, CLR.
    GridColumns { id: i64 },
    /// About how many rows table `id` has (None for views).
    RowCount { id: i64 },
    /// Whether the database reads without locks: read-committed snapshot,
    /// snapshot isolation allowed.
    Isolation,
    /// Generated T-SQL (a row's full value).
    Raw { sql: String, params: Vec<String> },
}

/// Seconds since the Unix epoch of a `datetime` in the server's time.
fn unix(expr: &str) -> String {
    format!("DATEDIFF_BIG(SECOND, '19700101', DATEADD(MINUTE, DATEDIFF(MINUTE, SYSDATETIME(), SYSUTCDATETIME()), {expr}))")
}

/// A column's (or alias type's) type as T-SQL writes it: `c` has
/// max_length, precision and scale, `ty` is its type in `sys.types`.
fn type_text(c: &str, ty: &str) -> String {
    format!(
        "CASE WHEN {ty}.is_user_defined = 1 THEN QUOTENAME(SCHEMA_NAME({ty}.schema_id)) + '.' + QUOTENAME({ty}.name) \
WHEN {ty}.name IN ('varchar', 'char', 'varbinary', 'binary') THEN {ty}.name + '(' + CASE WHEN {c}.max_length = -1 THEN 'max' ELSE CAST({c}.max_length AS varchar(10)) END + ')' \
WHEN {ty}.name IN ('nvarchar', 'nchar') THEN {ty}.name + '(' + CASE WHEN {c}.max_length = -1 THEN 'max' ELSE CAST({c}.max_length / 2 AS varchar(10)) END + ')' \
WHEN {ty}.name IN ('decimal', 'numeric') THEN {ty}.name + '(' + CAST({c}.precision AS varchar(10)) + ',' + CAST({c}.scale AS varchar(10)) + ')' \
WHEN {ty}.name IN ('datetime2', 'time', 'datetimeoffset') THEN {ty}.name + '(' + CAST({c}.scale AS varchar(10)) + ')' \
ELSE {ty}.name END"
    )
}

/// System objects: hidden, as hidden files are.
fn hidden(shipped: &str, schema: &str) -> String {
    format!("CAST(CASE WHEN {shipped} = 1 OR {schema} IN ('sys', 'INFORMATION_SCHEMA') THEN 1 ELSE 0 END AS bit)")
}

/// Allocated bytes of the partitions matching `filter` (on `p`).
fn allocated(filter: &str) -> String {
    format!(
        "(SELECT SUM(a.total_pages) * CAST(8192 AS bigint) FROM sys.partitions p JOIN sys.allocation_units a \
ON (a.type IN (1, 3) AND a.container_id = p.hobt_id) OR (a.type = 2 AND a.container_id = p.partition_id) WHERE {filter})"
    )
}

/// The columns of index `index` of object `object`, in key order (`key`)
/// or included; `quoted`: in brackets, for scripts.
fn index_columns(object: &str, index: &str, key: bool, quoted: bool) -> String {
    let name = if quoted { "QUOTENAME(c.name)" } else { "c.name" };
    let (filter, desc, order) = if key {
        ("ic.key_ordinal > 0", " + CASE WHEN ic.is_descending_key = 1 THEN ' DESC' ELSE '' END", "ic.key_ordinal")
    } else {
        ("ic.is_included_column = 1", "", "ic.index_column_id")
    };
    format!(
        "(SELECT STRING_AGG(CAST({name}{desc} AS nvarchar(max)), ', ') WITHIN GROUP (ORDER BY {order}) FROM sys.index_columns ic \
JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
WHERE ic.object_id = {object} AND ic.index_id = {index} AND {filter})"
    )
}

/// A foreign key's columns, its own or (`referenced`) those it refers to.
fn foreign_columns(fk: &str, referenced: bool, quoted: bool) -> String {
    let name = if quoted { "QUOTENAME(c.name)" } else { "c.name" };
    let (object, column) = if referenced { ("referenced_object_id", "referenced_column_id") } else { ("parent_object_id", "parent_column_id") };
    format!(
        "(SELECT STRING_AGG(CAST({name} AS nvarchar(max)), ', ') WITHIN GROUP (ORDER BY fc.constraint_column_id) \
FROM sys.foreign_key_columns fc JOIN sys.columns c ON c.object_id = fc.{object} AND c.column_id = fc.{column} \
WHERE fc.constraint_object_id = {fk})"
    )
}

/// `sys.objects` types of each kind of module.
fn object_types(kind: Kind) -> &'static str {
    match kind {
        Kind::Tables => "('U')",
        Kind::Views => "('V')",
        Kind::Procedures => "('P', 'PC', 'X', 'RF')",
        Kind::Functions => "('FN', 'IF', 'TF', 'FS', 'FT', 'AF')",
        Kind::Synonyms => "('SN')",
        _ => "('')",
    }
}

impl Query {
    /// Whether it is about one database (run in it).
    pub fn in_database(&self) -> bool {
        !matches!(self, Query::Databases { .. } | Query::Database { .. })
    }

    /// Its T-SQL, and the values of its parameters `@P1`, `@P2`… (names;
    /// numbers are written into the text).
    pub fn sql(&self) -> (String, Vec<String>) {
        let none = Vec::new();
        match self {
            Query::Databases { sizes } => {
                let size = if *sizes {
                    "(SELECT SUM(CAST(f.size AS bigint)) * 8192 FROM sys.master_files f WHERE f.database_id = d.database_id)"
                } else {
                    "CAST(NULL AS bigint)"
                };
                (
                    format!(
                        "SELECT NULL, d.name, CAST(CASE WHEN HAS_DBACCESS(d.name) = 1 THEN 0 ELSE 1 END AS bit), {size}, d.state_desc, \
d.recovery_model_desc, CAST(d.compatibility_level AS bigint), {} FROM sys.databases d",
                        unix("d.create_date")
                    ),
                    none,
                )
            }
            Query::Database { name } => ("SELECT name FROM sys.databases WHERE name = @P1".into(), vec![name.clone()]),
            Query::Objects { kind } => (objects(*kind), none),
            Query::Object { kind, name } => {
                let schema = name.schema.clone().unwrap_or_default();
                let sql = match kind {
                    Kind::Types => "SELECT CAST(t.user_type_id AS bigint), s.name, t.name FROM sys.types t JOIN sys.schemas s ON s.schema_id = t.schema_id \
WHERE t.is_user_defined = 1 AND s.name = @P1 AND t.name = @P2"
                        .to_owned(),
                    Kind::Schemas => "SELECT CAST(schema_id AS bigint), NULL, name FROM sys.schemas WHERE name = @P2".to_owned(),
                    Kind::Users => "SELECT CAST(principal_id AS bigint), NULL, name FROM sys.database_principals \
WHERE name = @P2 AND type IN ('S', 'U', 'G', 'E', 'X', 'C', 'K')"
                        .to_owned(),
                    kind => format!(
                        "SELECT CAST(o.object_id AS bigint), s.name, o.name FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
WHERE o.type IN {} AND s.name = @P1 AND o.name = @P2",
                        object_types(*kind)
                    ),
                };
                (sql, vec![schema, name.name.clone()])
            }
            Query::Part { part, id } => (part_sql(*part, *id), none),
            Query::Trigger { parent, name } => {
                (format!("SELECT CAST(object_id AS bigint), NULL, name FROM sys.triggers WHERE parent_id = {parent} AND name = @P1"), vec![name.clone()])
            }
            Query::Definition { id } => (format!("SELECT definition FROM sys.sql_modules WHERE object_id = {id}"), none),
            Query::Synonym { id } => (format!("SELECT base_object_name FROM sys.synonyms WHERE object_id = {id}"), none),
            Query::Type { id } => (
                format!(
                    "SELECT {}, CAST(t.is_nullable AS bit), CAST(t.is_table_type AS bit), CAST(tt.type_table_object_id AS bigint) \
FROM sys.types t LEFT JOIN sys.types bt ON bt.user_type_id = t.system_type_id LEFT JOIN sys.table_types tt ON tt.user_type_id = t.user_type_id \
WHERE t.user_type_id = {id}",
                    type_text("t", "bt")
                ),
                none,
            ),
            Query::Schema { id } => (format!("SELECT USER_NAME(principal_id) FROM sys.schemas WHERE schema_id = {id}"), none),
            Query::GridColumns { id } => (
                format!(
                    "SELECT c.name, CASE WHEN c.system_type_id = 240 THEN TYPE_NAME(c.user_type_id) ELSE TYPE_NAME(c.system_type_id) END, {}, \
CAST(c.is_nullable AS bit), CAST(c.max_length AS bigint), CAST(CASE WHEN c.system_type_id = 240 THEN 1 ELSE 0 END AS bit) \
FROM sys.columns c JOIN sys.types ty ON ty.user_type_id = c.user_type_id WHERE c.object_id = {id} ORDER BY c.column_id",
                    type_text("c", "ty")
                ),
                none,
            ),
            Query::RowCount { id } => {
                (format!("SELECT SUM(p.rows) FROM sys.partitions p WHERE p.object_id = {id} AND p.index_id IN (0, 1)"), none)
            }
            Query::Isolation => (
                "SELECT CAST(is_read_committed_snapshot_on AS bit), CAST(CASE WHEN snapshot_isolation_state = 1 THEN 1 ELSE 0 END AS bit) \
FROM sys.databases WHERE name = DB_NAME()"
                    .into(),
                none,
            ),
            Query::Raw { sql, params } => (sql.clone(), params.clone()),
            Query::User { id } => (
                format!(
                    "SELECT type, SUSER_SNAME(sid), default_schema_name, authentication_type_desc FROM sys.database_principals WHERE principal_id = {id}"
                ),
                none,
            ),
        }
    }
}

/// The objects of `kind`: `schema, name, hidden`, then their layout's
/// values.
fn objects(kind: Kind) -> String {
    let created = |t: &str| unix(&format!("{t}.create_date"));
    let modified = |t: &str| unix(&format!("{t}.modify_date"));
    match kind {
        Kind::Tables => format!(
            "SELECT s.name, t.name, {}, (SELECT SUM(p.rows) FROM sys.partitions p WHERE p.object_id = t.object_id AND p.index_id IN (0, 1)), \
{}, {}, {} FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id",
            hidden("t.is_ms_shipped", "s.name"),
            allocated("p.object_id = t.object_id"),
            created("t"),
            modified("t"),
        ),
        Kind::Views => format!(
            "SELECT s.name, v.name, {}, {}, {} FROM sys.views v JOIN sys.schemas s ON s.schema_id = v.schema_id",
            hidden("v.is_ms_shipped", "s.name"),
            created("v"),
            modified("v"),
        ),
        Kind::Procedures | Kind::Functions => format!(
            "SELECT s.name, o.name, {}, CASE o.type WHEN 'P' THEN 'Procedure' WHEN 'PC' THEN 'CLR procedure' WHEN 'X' THEN 'Extended procedure' \
WHEN 'RF' THEN 'Replication filter' WHEN 'FN' THEN 'Scalar' WHEN 'IF' THEN 'Inline table' WHEN 'TF' THEN 'Table' WHEN 'FS' THEN 'CLR scalar' \
WHEN 'FT' THEN 'CLR table' WHEN 'AF' THEN 'Aggregate' ELSE o.type_desc END, {}, {} \
FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE o.type IN {}",
            hidden("o.is_ms_shipped", "s.name"),
            created("o"),
            modified("o"),
            object_types(kind),
        ),
        Kind::Synonyms => format!(
            "SELECT s.name, n.name, {}, n.base_object_name, {}, {} FROM sys.synonyms n JOIN sys.schemas s ON s.schema_id = n.schema_id",
            hidden("n.is_ms_shipped", "s.name"),
            created("n"),
            modified("n"),
        ),
        Kind::Types => format!(
            "SELECT s.name, t.name, CAST(0 AS bit), CASE WHEN t.is_table_type = 1 THEN 'Table type' ELSE {} + CASE WHEN t.is_nullable = 0 \
THEN ' NOT NULL' ELSE '' END END, CAST(NULL AS bigint), CAST(NULL AS bigint) \
FROM sys.types t JOIN sys.schemas s ON s.schema_id = t.schema_id LEFT JOIN sys.types bt ON bt.user_type_id = t.system_type_id \
WHERE t.is_user_defined = 1",
            type_text("t", "bt"),
        ),
        Kind::Schemas => "SELECT NULL, s.name, CAST(CASE WHEN s.schema_id >= 16384 OR s.name IN ('sys', 'INFORMATION_SCHEMA', 'guest') \
THEN 1 ELSE 0 END AS bit), USER_NAME(s.principal_id) FROM sys.schemas s"
            .to_owned(),
        Kind::Users => format!(
            "SELECT NULL, p.name, CAST(CASE WHEN p.principal_id IN (2, 3, 4) THEN 1 ELSE 0 END AS bit), CASE p.type WHEN 'S' THEN 'SQL user' \
WHEN 'U' THEN 'Windows user' WHEN 'G' THEN 'Windows group' WHEN 'E' THEN 'Entra user' WHEN 'X' THEN 'Entra group' \
WHEN 'C' THEN 'Certificate user' WHEN 'K' THEN 'Key user' END, p.default_schema_name, {}, {} \
FROM sys.database_principals p WHERE p.type IN ('S', 'U', 'G', 'E', 'X', 'C', 'K')",
            created("p"),
            modified("p"),
        ),
    }
}

/// A part of table or view `id`: `NULL, name, hidden`, the layout's
/// values, then what scripts need.
fn part_sql(part: Part, id: i64) -> String {
    match part {
        // Then: default's name, collation (if not the database's), is
        // computed, persisted.
        Part::Columns => format!(
            "SELECT NULL, c.name, CAST(0 AS bit), CAST(c.column_id AS bigint), {}, CASE WHEN c.is_nullable = 1 THEN 'NULL' ELSE 'NOT NULL' END, \
dc.definition, CASE WHEN c.is_identity = 1 THEN 'IDENTITY(' + CAST(ic.seed_value AS nvarchar(40)) + ',' + CAST(ic.increment_value AS nvarchar(40)) + ')' \
WHEN cc.definition IS NOT NULL THEN 'AS ' + cc.definition + CASE WHEN cc.is_persisted = 1 THEN ' PERSISTED' ELSE '' END END, \
dc.name, CASE WHEN c.collation_name COLLATE DATABASE_DEFAULT <> CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS nvarchar(128)) \
COLLATE DATABASE_DEFAULT THEN c.collation_name END, CAST(CASE WHEN cc.definition IS NULL THEN 0 ELSE 1 END AS bit) \
FROM sys.columns c JOIN sys.types ty ON ty.user_type_id = c.user_type_id \
LEFT JOIN sys.default_constraints dc ON dc.object_id = c.default_object_id \
LEFT JOIN sys.identity_columns ic ON ic.object_id = c.object_id AND ic.column_id = c.column_id \
LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id \
WHERE c.object_id = {id}",
            type_text("c", "ty")
        ),
        // Then: kind (PK, UQ, F), clustered, columns quoted, referenced
        // table and columns quoted, on delete, on update.
        Part::Keys => format!(
            "SELECT NULL, kc.name, CAST(0 AS bit), CASE kc.type WHEN 'PK' THEN 'PRIMARY KEY' ELSE 'UNIQUE' END, {}, CAST(NULL AS nvarchar(max)), \
CAST(kc.type AS nvarchar(2)), CAST(CASE WHEN i.type = 1 THEN 1 ELSE 0 END AS bit), {}, CAST(NULL AS nvarchar(max)), CAST(NULL AS nvarchar(max)), \
CAST(NULL AS nvarchar(60)), CAST(NULL AS nvarchar(60)) \
FROM sys.key_constraints kc JOIN sys.indexes i ON i.object_id = kc.parent_object_id AND i.index_id = kc.unique_index_id \
WHERE kc.parent_object_id = {id} \
UNION ALL \
SELECT NULL, fk.name, CAST(0 AS bit), 'FOREIGN KEY', {}, OBJECT_SCHEMA_NAME(fk.referenced_object_id) + '.' + OBJECT_NAME(fk.referenced_object_id) \
+ ' (' + {} + ')', CAST('F' AS nvarchar(2)), CAST(0 AS bit), {}, \
QUOTENAME(OBJECT_SCHEMA_NAME(fk.referenced_object_id)) + '.' + QUOTENAME(OBJECT_NAME(fk.referenced_object_id)), {}, \
CAST(fk.delete_referential_action_desc AS nvarchar(60)), CAST(fk.update_referential_action_desc AS nvarchar(60)) \
FROM sys.foreign_keys fk WHERE fk.parent_object_id = {id}",
            index_columns("kc.parent_object_id", "kc.unique_index_id", true, false),
            index_columns("kc.parent_object_id", "kc.unique_index_id", true, true),
            foreign_columns("fk.object_id", false, false),
            foreign_columns("fk.object_id", true, false),
            foreign_columns("fk.object_id", false, true),
            foreign_columns("fk.object_id", true, true),
        ),
        // Then: index type (1 clustered, 2 nonclustered…), unique, made by
        // a constraint, key and included columns quoted, filter.
        Part::Indexes => format!(
            "SELECT NULL, i.name, CAST(0 AS bit), LOWER(i.type_desc) + CASE WHEN i.is_disabled = 1 THEN ' (disabled)' ELSE '' END, \
CASE WHEN i.is_primary_key = 1 THEN 'primary key' WHEN i.is_unique_constraint = 1 THEN 'unique key' WHEN i.is_unique = 1 THEN 'unique' ELSE '' END, \
{}, {}, {}, CAST(i.type AS bigint), CAST(i.is_unique AS bit), CAST(CASE WHEN i.is_primary_key = 1 OR i.is_unique_constraint = 1 THEN 1 ELSE 0 END AS bit), \
{}, {}, i.filter_definition \
FROM sys.indexes i WHERE i.object_id = {id} AND i.type > 0 AND i.is_hypothetical = 0",
            index_columns("i.object_id", "i.index_id", true, false),
            index_columns("i.object_id", "i.index_id", false, false),
            allocated("p.object_id = i.object_id AND p.index_id = i.index_id"),
            index_columns("i.object_id", "i.index_id", true, true),
            index_columns("i.object_id", "i.index_id", false, true),
        ),
        Part::Constraints => format!(
            "SELECT NULL, cc.name, CAST(0 AS bit), 'CHECK', COL_NAME(cc.parent_object_id, cc.parent_column_id), cc.definition \
FROM sys.check_constraints cc WHERE cc.parent_object_id = {id} \
UNION ALL \
SELECT NULL, dc.name, CAST(0 AS bit), 'DEFAULT', COL_NAME(dc.parent_object_id, dc.parent_column_id), dc.definition \
FROM sys.default_constraints dc WHERE dc.parent_object_id = {id}"
        ),
        Part::Triggers => format!(
            "SELECT NULL, t.name, CAST(t.is_ms_shipped AS bit), CASE WHEN t.is_instead_of_trigger = 1 THEN 'INSTEAD OF ' ELSE 'AFTER ' END \
+ ISNULL((SELECT STRING_AGG(te.type_desc, ', ') FROM sys.trigger_events te WHERE te.object_id = t.object_id), '') \
+ CASE WHEN t.is_disabled = 1 THEN ' (disabled)' ELSE '' END, {}, {} \
FROM sys.triggers t JOIN sys.objects o ON o.object_id = t.object_id WHERE t.parent_id = {id}",
            unix("o.create_date"),
            unix("o.modify_date"),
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

fn created() -> ColumnDef {
    ColumnDef::new("created", "Created", ColumnType::DateTime)
}

fn modified() -> ColumnDef {
    ColumnDef::new("modified", "Modified", ColumnType::DateTime)
}

/// A text column that can hold long values (expressions, lists of
/// columns, names in other databases): `width` wide, not as wide as its
/// longest value.
fn long(key: &str, label: &str, width: f32) -> ColumnDef {
    ColumnDef { width: Some(width), ..text(key, label) }
}

/// `column`, not shown until the user turns it on.
fn off(column: ColumnDef) -> ColumnDef {
    ColumnDef { visible: false, ..column }
}

/// The top level's columns: the saved connections'.
pub fn root_columns() -> Vec<ColumnDef> {
    vec![name(), text("server", "Server"), text("sign_in", "Sign-in"), text("database", "Database")]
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

/// Every layout, by key: databases, each kind's objects, each part's
/// items; each with the icon of its items, as SSMS draws them.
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
    // order SSMS shows them, not by name.
    // With how many objects each folder holds (looked up for folders on
    // screen, after they are listed).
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
    // Objects that are `.sql` files show the extension apart, as files do.
    let ext = || ColumnDef::new("ext", "Ext", ColumnType::Ext);
    // Dates shown: when a module was last changed (a deployment), not when
    // it was created; for types neither, which rarely change.
    let modules = |type_label: &str, changes: bool| {
        let modified = if changes { modified() } else { off(modified()) };
        vec![name(), ext(), text("type", type_label), off(created()), modified]
    };
    vec![
        layout(
            DATABASES,
            "Databases",
            icon::DATABASE,
            vec![
                name(),
                ColumnDef::new("size", "Size", ColumnType::Size),
                text("state", "State"),
                text("recovery", "Recovery"),
                ColumnDef { width: Some(48.0), ..ColumnDef::new("compat", "Level", ColumnType::Number) },
                created(),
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
                off(created()),
                modified(),
            ],
        ),
        layout("views", "Views", icon::VIEW, vec![name(), off(created()), modified()]),
        layout("procedures", "Procedures", icon::PROCEDURE, modules("Type", true)),
        layout("functions", "Functions", icon::FUNCTION, modules("Type", true)),
        layout("types", "Types", icon::TYPE, modules("Base type", false)),
        layout("triggers", "Triggers", icon::TRIGGER, modules("Fires", true)),
        layout("synonyms", "Synonyms", icon::SYNONYM, vec![name(), ext(), long("target", "Target", 180.0), off(created()), off(modified())]),
        layout("schemas", "Schemas", icon::SCHEMA, vec![name(), ext(), text("owner", "Owner")]),
        layout("users", "Users", icon::USER, vec![name(), ext(), text("type", "Type"), text("schema", "Default schema"), off(created()), off(modified())]),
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
                long("extra", "Identity / computed", 140.0),
            ],
        ),
        layout("keys", "Keys", icon::KEY, vec![name(), text("type", "Type"), long("columns", "Columns", 140.0), long("references", "References", 180.0)]),
        layout(
            "indexes",
            "Indexes",
            icon::INDEX,
            vec![
                name(),
                text("type", "Type"),
                text("unique", "Unique"),
                long("columns", "Columns", 140.0),
                long("included", "Included", 120.0),
                ColumnDef::new("size", "Size", ColumnType::Size),
            ],
        ),
        layout("constraints", "Constraints", icon::CONSTRAINT, vec![name(), text("type", "Type"), text("column", "Column"), long("definition", "Definition", 180.0)]),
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
        Kind::Types => "types",
        Kind::Synonyms => "synonyms",
        Kind::Schemas => "schemas",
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

/// Items from listing rows (`schema, name, hidden, values…`) of a folder
/// of layout `layout`: folders (`dirs`), or files named `name` + `ext`.
pub fn entries(rows: &Rows, layout: &str, dirs: bool, ext: &str) -> Vec<Entry> {
    let n = inline_count(layout);
    rows.iter()
        .filter_map(|row| {
            let name = row.get(1)?.text()?;
            let obj = ObjName::new(row.first().and_then(Cell::text), name);
            let shown = item_name(&obj.display());
            Some(Entry {
                name: if dirs { shown } else { format!("{shown}{ext}") },
                kind: if dirs { ItemKind::Dir } else { ItemKind::File },
                hidden: row.get(2).is_some_and(Cell::flag),
                link: false,
                values: row.iter().skip(3).take(n).map(Cell::value).collect(),
            })
        })
        .collect()
}

/// `ObjName` of a lookup's row (`id, schema, name`).
pub fn found(rows: &Rows) -> Option<(i64, ObjName)> {
    let row = rows.first()?;
    Some((row.first()?.int()?, ObjName::new(row.get(1).and_then(Cell::text), row.get(2)?.text()?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_layout_has_a_name_column_first() {
        for layout in layouts() {
            assert_eq!(layout.columns[0].kind, ColumnType::Name, "{}", layout.key);
            assert!(!layout.key.is_empty());
        }
        for kind in Kind::ALL {
            assert!(layouts().iter().any(|l| l.key == kind_layout(kind)), "{kind:?}");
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
        let rows = vec![
            vec![Cell::Text("dbo".into()), Cell::Text("Customers".into()), Cell::Bool(false), Cell::Int(12), Cell::Int(8192), Cell::Null, Cell::Int(1)],
            vec![Cell::Text("sys".into()), Cell::Text("a/b".into()), Cell::Bool(true), Cell::Null],
        ];
        let items = entries(&rows, "tables", true, "");
        assert_eq!(items[0].name, "dbo.Customers");
        assert_eq!(items[0].kind, ItemKind::Dir);
        assert_eq!(items[0].values, [Value::Int(12), Value::Int(8192), Value::Null, Value::Int(1)]);
        assert_eq!(items[1].name, "sys.a\u{2215}b");
        assert!(items[1].hidden);
        // Extra columns (for scripts) aren't values.
        let rows = vec![vec![Cell::Null, Cell::Text("x".into()), Cell::Bool(false), Cell::Text("AFTER INSERT".into()), Cell::Int(1), Cell::Int(2), Cell::Text("more".into())]];
        let items = entries(&rows, "procedures", false, ".sql");
        assert_eq!(items[0].name, "x.sql");
        assert_eq!(items[0].values.len(), 3);
    }

    #[test]
    fn queries_bind_names_and_write_numbers() {
        let (sql, params) = Query::Object { kind: Kind::Tables, name: ObjName::new(Some("dbo"), "Customers") }.sql();
        assert!(sql.contains("o.type IN ('U')"));
        assert_eq!(params, ["dbo", "Customers"]);
        let (sql, params) = Query::Part { part: Part::Columns, id: 42 }.sql();
        assert!(sql.contains("c.object_id = 42") && params.is_empty());
        assert!(!Query::Databases { sizes: true }.in_database());
        assert!(Query::Objects { kind: Kind::Views }.in_database());
        assert!(!Query::Databases { sizes: false }.sql().0.contains("master_files"));
    }
}
