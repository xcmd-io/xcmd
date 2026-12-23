//! A table's or view's rows for the grid (F3), read as the kit's grid
//! asks (see `xcmd_plugin_kit::sql::grid`).
//!
//! * The query runs on a connection of its own. InnoDB reads it from a
//!   snapshot, without locks; other engines (MyISAM, Aria) lock the table
//!   while it is open, so the grid says so and closes it sooner.
//! * Every query holds a metadata lock on the table while open, which an
//!   `ALTER TABLE` waits for, and everything after it: a grid left alone
//!   closes its query after [`idle_close`].
//! * Long values are cut on the server ([`CUT`] characters, bytes for
//!   binary); `cell` reads one whole by the row's key, if the table has
//!   one.

use std::time::Duration;

use xcmd_plugin_kit::sql::grid::{self, Full, Source};
use xcmd_plugin_kit::{Failure, Job, Result};
use xcmd_protocol::{code, GridColumn, RowValue, SortKey};

use crate::catalog::{Cell, Query, RowStream, Rows, Server};
use crate::paths::{quote, unquote_list};

/// Characters of a long value sent with its row (bytes of a binary one).
pub const CUT: usize = 1000;

/// Engines that read without locks (from a snapshot).
const SNAPSHOT_ENGINES: [&str; 3] = ["innodb", "xtradb", "rocksdb"];

/// A query not asked for rows this long is closed: sooner where it locks
/// the table (`locking`).
pub fn idle_close(locking: bool) -> Duration {
    if locking { Duration::from_secs(60) } else { Duration::from_secs(5 * 60) }
}

/// Whether reading a table of `engine` (None: a view) locks it, and the
/// note the grid shows then.
pub fn locking(engine: Option<&str>) -> Option<String> {
    let engine = engine?;
    (!SNAPSHOT_ENGINES.iter().any(|e| e.eq_ignore_ascii_case(engine))).then(|| format!("{engine}: writes wait while the rows are open"))
}

/// How a column's values are read and shown.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub grid: GridColumn,
    /// What is selected: the value, then for long ones their length in
    /// characters (bytes for binary) and in bytes.
    exprs: Vec<String>,
    cut: bool,
    quoted: String,
    /// The key's value as selected, and as compared (`?` its value).
    key_expr: Option<(String, String)>,
    /// The full value, for `cell`.
    full: String,
}

/// What reading a table's rows needs.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub columns: Vec<Column>,
    /// `` `db`.`name` ``.
    pub from: String,
    /// The columns of the key `cell` finds rows by (indexes into
    /// `columns`); empty: none.
    pub key: Vec<usize>,
}

/// How a column of data type `ty` (`int`, `varchar`…) is read; `sql` is
/// its type as written (`int(10) unsigned`).
fn column(name: &str, ty: &str, sql: &str, null: bool) -> Column {
    let c = quote(name);
    let ty = ty.to_ascii_lowercase();
    let hex = |e: &str| format!("CONCAT('0x', HEX({e}))");
    let long_text = || (vec![format!("LEFT({c}, {CUT})"), format!("CHAR_LENGTH({c})"), format!("LENGTH({c})")], true);
    let plain = || (vec![c.clone()], false);
    let compare = || Some((c.clone(), format!("{c} = ?")));
    // (kind, exprs and cut, sortable, key, full)
    let (kind, (exprs, cut), sortable, key_expr, full) = match ty.as_str() {
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" => ("number", plain(), true, compare(), c.clone()),
        "decimal" | "numeric" | "dec" | "fixed" => ("number", plain(), true, compare(), c.clone()),
        "float" | "double" | "real" => ("number", plain(), true, None, c.clone()),
        "bit" => ("number", (vec![format!("CAST({c} AS UNSIGNED)")], false), true, None, format!("CAST({c} AS UNSIGNED)")),
        "date" | "datetime" | "timestamp" | "time" | "year" => ("date", plain(), true, compare(), c.clone()),
        "char" | "varchar" | "enum" | "set" | "uuid" | "inet4" | "inet6" => ("text", plain(), true, compare(), c.clone()),
        "tinytext" | "text" | "mediumtext" | "longtext" | "json" | "long" => ("text", long_text(), true, None, c.clone()),
        "binary" | "varbinary" => {
            // Short ones whole; UUIDs as BINARY(16) are keys.
            ("binary", (vec![hex(&c)], false), true, Some((format!("HEX({c})"), format!("{c} = UNHEX(?)"))), hex(&c))
        }
        "tinyblob" | "blob" | "mediumblob" | "longblob" => (
            "binary",
            (vec![hex(&format!("SUBSTRING({c}, 1, {CUT})")), format!("LENGTH({c})"), format!("LENGTH({c})")], true),
            true,
            None,
            hex(&c),
        ),
        "geometry" | "point" | "linestring" | "polygon" | "multipoint" | "multilinestring" | "multipolygon" | "geometrycollection"
        | "geomcollection" => {
            ("text", (vec![format!("LEFT(ST_AsText({c}), {CUT})"), format!("CHAR_LENGTH(ST_AsText({c}))"), format!("LENGTH({c})")], true), false, None, format!("ST_AsText({c})"))
        }
        _ => ("text", (vec![format!("LEFT(CAST({c} AS CHAR), {CUT})"), format!("CHAR_LENGTH(CAST({c} AS CHAR))"), format!("LENGTH({c})")], true), false, None, format!("CAST({c} AS CHAR)")),
    };
    Column {
        grid: GridColumn { name: name.to_owned(), kind: kind.to_owned(), sql: sql.to_owned(), null, key: false, sortable },
        exprs,
        cut,
        quoted: c,
        key_expr,
        full,
    }
}

impl Plan {
    /// From the rows of `Query::GridColumns` and of the Indexes part (see
    /// `catalog::part_sql`): the key is the primary key, else a unique
    /// index whose columns are all NOT NULL (MySQL lets a unique index hold
    /// many NULLs), the fewest columns first; never one on a prefix or an
    /// expression, and only if each of its columns can be compared again.
    pub fn new(from: String, columns: &Rows, indexes: &Rows) -> Plan {
        let text = |r: &Vec<Cell>, i: usize| r.get(i).and_then(Cell::text).map(str::to_owned);
        let mut out: Vec<Column> = columns
            .iter()
            .filter_map(|r| Some(column(&text(r, 0)?, &text(r, 1).unwrap_or_default(), &text(r, 2).unwrap_or_default(), r.get(3).is_some_and(Cell::flag))))
            .collect();
        let position = |name: &str| out.iter().position(|c| c.grid.name == name);
        let mut candidates: Vec<(bool, usize, Vec<usize>)> = indexes
            .iter()
            .filter(|i| i.get(6).is_some_and(Cell::flag))
            .filter(|i| !i.get(8).is_some_and(Cell::flag) && !i.get(9).is_some_and(Cell::flag) && !i.get(10).is_some_and(Cell::flag))
            .filter_map(|i| {
                let key: Option<Vec<usize>> = unquote_list(&text(i, 7)?).iter().map(|n| position(n)).collect();
                let key = key.filter(|k| !k.is_empty())?;
                let primary = text(i, 0).as_deref() == Some("PRIMARY");
                Some((!primary, key.len(), key))
            })
            .filter(|(.., key)| key.iter().all(|&k| out[k].key_expr.is_some()))
            .collect();
        candidates.sort();
        let key = candidates.into_iter().next().map(|(.., key)| key).unwrap_or_default();
        for &k in &key {
            out[k].grid.key = true;
        }
        Plan { columns: out, from, key }
    }

    pub fn grid(&self) -> Vec<GridColumn> {
        self.columns.iter().map(|c| c.grid.clone()).collect()
    }

    /// The query: each column's expressions, then the key's values.
    pub fn sql(&self, sort: &[SortKey]) -> Result<String> {
        let mut select: Vec<String> = self.columns.iter().flat_map(|c| c.exprs.iter().cloned()).collect();
        for &k in &self.key {
            select.push(self.columns[k].key_expr.as_ref().map_or_else(|| self.columns[k].quoted.clone(), |(e, _)| e.clone()));
        }
        let mut order = Vec::new();
        for key in sort {
            let column = self
                .columns
                .iter()
                .find(|c| c.grid.name == key.column)
                .ok_or_else(|| Failure::new(code::INVALID_VALUE, format!("There's no column {}", key.column)))?;
            if !column.grid.sortable {
                return Err(Failure::new(code::INVALID_VALUE, format!("{} ({}) can't be sorted by", key.column, column.grid.sql)));
            }
            order.push(format!("{}{}", column.quoted, if key.desc { " DESC" } else { "" }));
        }
        let order = if order.is_empty() { String::new() } else { format!(" ORDER BY {}", order.join(", ")) };
        Ok(format!("SELECT {} FROM {}{order}", select.join(", "), self.from))
    }

    /// A row's values, and its key's (as text). The values come as text
    /// (or NULL); numbers are made numbers again.
    pub fn row(&self, cells: &[Cell]) -> (Vec<RowValue>, Vec<String>) {
        let mut at = 0;
        let mut values = Vec::with_capacity(self.columns.len());
        for c in &self.columns {
            let value = cells.get(at).cloned().unwrap_or(Cell::Null);
            let length = |i: usize| cells.get(at + i).and_then(Cell::int).unwrap_or(0);
            let (count, bytes) = if c.cut { (length(1), length(2)) } else { (0, 0) };
            at += c.exprs.len();
            values.push(match value {
                Cell::Null => RowValue::Null,
                Cell::Text(text) if c.cut && count > CUT as i64 => RowValue::Cut { text, len: bytes.max(0) as u64 },
                Cell::Text(text) if c.grid.kind == "number" && !text.contains(['.', 'e', 'E']) => text.parse().map_or(RowValue::Text(text), RowValue::Int),
                Cell::Text(text) if c.grid.kind == "number" && c.key_expr.is_none() => text.parse().map_or(RowValue::Text(text), RowValue::Float),
                Cell::Text(text) => RowValue::Text(text),
                Cell::Int(i) => RowValue::Int(i),
                Cell::Float(f) => RowValue::Float(f),
            });
        }
        let key = cells[at.min(cells.len())..].iter().map(|c| c.text().unwrap_or_default().to_owned()).collect();
        (values, key)
    }

    /// The query for one value of the row with key values `key`.
    pub fn cell_sql(&self, column: &str, key: &[String]) -> Result<(String, Vec<String>)> {
        let c = self
            .columns
            .iter()
            .find(|c| c.grid.name == column)
            .ok_or_else(|| Failure::new(code::INVALID_VALUE, format!("There's no column {column}")))?;
        if self.key.is_empty() || key.len() != self.key.len() {
            return Err(Failure::new(code::UNSUPPORTED, "The table has no key to find the row by, so only the start of the value can be shown"));
        }
        let filter: Vec<String> = self.key.iter().filter_map(|&k| self.columns[k].key_expr.as_ref().map(|(_, compare)| compare.clone())).collect();
        Ok((format!("SELECT {} FROM {} WHERE {} LIMIT 1", c.full, self.from, filter.join(" AND ")), key.to_vec()))
    }
}

/// Where an open table is.
pub struct Table {
    pub conn: String,
    pub plan: Plan,
    pub sql: String,
    /// Not asked for rows this long, its query is closed.
    pub idle: Duration,
}

/// Serves an open table until it is cancelled (the grid closed), as
/// [`grid::serve`] does.
pub async fn serve<S: Server>(server: &S, job: Job, table: Table) -> Result<()> {
    let columns = table.plan.columns.len();
    let idle = table.idle;
    grid::serve(&Open { server, table }, job, columns, idle).await
}

/// An open table's query, on the server.
struct Open<'a, S: Server> {
    server: &'a S,
    table: Table,
}

impl<S: Server> Source for Open<'_, S> {
    type Row = Vec<Cell>;

    async fn open(&self, job: &mut Job) -> Result<RowStream> {
        self.server.stream(job, &self.table.conn, self.table.sql.clone()).await
    }

    fn row(&self, row: Vec<Cell>) -> (Vec<RowValue>, Vec<String>) {
        self.table.plan.row(&row)
    }

    async fn cell(&self, job: &mut Job, column: &str, key: &[String]) -> Result<Full> {
        let table = &self.table;
        let (sql, params) = table.plan.cell_sql(column, key)?;
        let rows = self.server.query(job, &table.conn, &Query::Raw { sql, params }).await?;
        let binary = table.plan.columns.iter().any(|c| c.grid.name == column && c.grid.kind == "binary");
        let text = match rows.first().and_then(|r| r.first()) {
            Some(Cell::Text(t)) => t.clone(),
            Some(Cell::Int(i)) => i.to_string(),
            Some(Cell::Float(f)) => f.to_string(),
            Some(Cell::Null) => String::new(),
            None => return Err(Failure::new(code::NOT_FOUND, "The row is gone (changed meanwhile?)")),
        };
        Ok(Full::new(text, binary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    /// name, data type, as written, nullable
    fn col(name: &str, ty: &str, sql: &str, null: bool) -> Vec<Cell> {
        vec![t(name), t(ty), t(sql), Cell::Int(null as i64)]
    }

    /// An Indexes row: name, unique, quoted columns, nullable, prefix,
    /// expression.
    fn index(name: &str, unique: bool, columns: &str, nullable: bool, prefix: bool) -> Vec<Cell> {
        vec![
            t(name), Cell::Int(0), t("BTREE"), t(""), t(""), t(""),
            Cell::Int(unique as i64), t(columns), Cell::Int(nullable as i64), Cell::Int(prefix as i64), Cell::Int(0),
        ]
    }

    fn columns() -> Rows {
        vec![
            col("id", "int", "int(11)", false),
            col("email", "varchar", "varchar(200)", true),
            col("notes", "longtext", "longtext", true),
            col("photo", "blob", "blob", true),
            col("born", "date", "date", true),
            col("uuid", "binary", "binary(16)", false),
            col("price", "decimal", "decimal(10,2)", false),
        ]
    }

    #[test]
    fn the_key_is_the_primary_key_else_a_unique_index_without_nulls() {
        let pk = index("PRIMARY", true, "`id`", false, false);
        let email = index("email", true, "`email`", true, false);
        let uuid = index("uuid", true, "`uuid`", false, false);
        let plan = Plan::new("`shop`.`t`".into(), &columns(), &vec![email.clone(), uuid.clone(), pk]);
        assert_eq!(plan.key, [0]);
        assert!(plan.columns[0].grid.key && !plan.columns[1].grid.key);
        // Without it: not the nullable one, the binary UUID will do.
        assert_eq!(Plan::new("t".into(), &columns(), &vec![email, uuid]).key, [5]);
        // A prefix, not unique, or a column that can't be compared again
        // (a blob): none.
        let prefix = index("p", true, "`email`", false, true);
        let plain = index("i", false, "`id`", false, false);
        let blob = index("b", true, "`photo`", false, false);
        assert!(Plan::new("t".into(), &columns(), &vec![prefix, plain, blob]).key.is_empty());
    }

    #[test]
    fn long_values_are_cut_on_the_server_and_marked() {
        let plan = Plan::new("`shop`.`t`".into(), &columns(), &vec![index("PRIMARY", true, "`id`", false, false)]);
        let sql = plan.sql(&[SortKey { column: "email".into(), desc: true }]).unwrap();
        assert_eq!(
            sql,
            "SELECT `id`, `email`, LEFT(`notes`, 1000), CHAR_LENGTH(`notes`), LENGTH(`notes`), \
CONCAT('0x', HEX(SUBSTRING(`photo`, 1, 1000))), LENGTH(`photo`), LENGTH(`photo`), `born`, CONCAT('0x', HEX(`uuid`)), `price`, `id` \
FROM `shop`.`t` ORDER BY `email` DESC"
        );
        assert!(plan.sql(&[SortKey { column: "nope".into(), desc: false }]).is_err());
        let long = "x".repeat(CUT);
        let (values, key) = plan.row(&[
            t("7"),
            t("a@b"),
            t(&long),
            t("5000"),
            t("5000"),
            t("0x8950"),
            t("2"),
            t("2"),
            Cell::Null,
            t("0x00FF"),
            t("12.50"),
            t("7"),
        ]);
        assert_eq!(values[0], RowValue::Int(7));
        assert_eq!(values[2], RowValue::Cut { text: long, len: 5000 });
        assert_eq!(values[3], RowValue::Text("0x8950".into()), "short: whole");
        assert_eq!(values[4], RowValue::Null);
        assert_eq!(values[6], RowValue::Text("12.50".into()), "decimals stay exact");
        assert_eq!(key, ["7"]);
        let (sql, params) = plan.cell_sql("notes", &key).unwrap();
        assert_eq!(sql, "SELECT `notes` FROM `shop`.`t` WHERE `id` = ? LIMIT 1");
        assert_eq!(params, ["7"]);
        // By a binary key: compared as bytes.
        let by_uuid = Plan::new("`shop`.`t`".into(), &columns(), &vec![index("uuid", true, "`uuid`", false, false)]);
        assert!(by_uuid.sql(&[]).unwrap().ends_with(", HEX(`uuid`) FROM `shop`.`t`"));
        assert_eq!(by_uuid.cell_sql("photo", &["00FF".into()]).unwrap().0, "SELECT CONCAT('0x', HEX(`photo`)) FROM `shop`.`t` WHERE `uuid` = UNHEX(?) LIMIT 1");
        assert!(Plan::new("t".into(), &columns(), &vec![]).cell_sql("notes", &[]).is_err());
    }

    #[test]
    fn engines_without_snapshots_lock_and_close_sooner() {
        assert_eq!(locking(Some("InnoDB")), None);
        assert_eq!(locking(None), None);
        assert!(locking(Some("MyISAM")).unwrap().contains("writes wait"));
        assert!(idle_close(true) < idle_close(false));
    }
}
