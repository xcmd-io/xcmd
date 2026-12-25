//! Paths: `/<connection>/<database>/<kind>/<object>[/<part>[/<member>]]`.
//!
//! * `""`: the saved connections.
//! * `/prod`: its databases. `/prod/shop`: the kinds of objects in it
//!   (Tables, Views, Procedures, Functions, Events).
//! * `/prod/shop/Tables/customers`: a table or view is a folder holding its
//!   parts (Columns, Keys, Indexes…) and `Create.sql`; other objects are
//!   `.sql` files (`refresh_totals.sql`).
//!
//! A database is MySQL's schema, so objects are named by their names alone.
//! A `/` in a name is shown as `∕` (U+2215), since `/` separates the path.

use xcmd_plugin_kit::{Failure, Result};
use xcmd_protocol::code;

/// What a path names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    Top,
    Server { conn: String },
    Database { conn: String, db: String },
    Kind { conn: String, db: String, kind: Kind },
    /// A table or view (a folder), or another object's `.sql` file.
    Object { conn: String, db: String, kind: Kind, name: String },
    /// A table's or view's `Create.sql`.
    Script { conn: String, db: String, kind: Kind, name: String },
    Part { conn: String, db: String, kind: Kind, name: String, part: Part },
    /// An item of a part (a column, an index, a trigger's `.sql`).
    Member { conn: String, db: String, kind: Kind, name: String, part: Part, member: String },
}

/// The kinds of objects in a database, each a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Tables,
    Views,
    Procedures,
    Functions,
    Events,
    /// The accounts with privileges in the database (or in all of them).
    Users,
}

impl Kind {
    /// In the order MySQL Workbench shows them, then the users.
    pub const ALL: [Kind; 6] = [Kind::Tables, Kind::Views, Kind::Procedures, Kind::Functions, Kind::Events, Kind::Users];

    pub fn folder(self) -> &'static str {
        match self {
            Kind::Tables => "Tables",
            Kind::Views => "Views",
            Kind::Procedures => "Procedures",
            Kind::Functions => "Functions",
            Kind::Events => "Events",
            Kind::Users => "Users",
        }
    }

    /// The kind whose folder is `name`, in any letter case.
    pub fn from_folder(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.folder().eq_ignore_ascii_case(name))
    }

    /// Its objects are folders (with parts), not `.sql` files.
    pub fn has_parts(self) -> bool {
        matches!(self, Kind::Tables | Kind::Views)
    }

    /// As `SHOW CREATE` names it.
    pub fn keyword(self) -> &'static str {
        match self {
            Kind::Tables => "TABLE",
            Kind::Views => "VIEW",
            Kind::Procedures => "PROCEDURE",
            Kind::Functions => "FUNCTION",
            Kind::Events => "EVENT",
            Kind::Users => "USER",
        }
    }

    /// The parts of its objects, in the order they are listed.
    pub fn parts(self) -> &'static [Part] {
        match self {
            Kind::Tables => &[Part::Columns, Part::Keys, Part::Constraints, Part::Triggers, Part::Indexes],
            Kind::Views => &[Part::Columns],
            _ => &[],
        }
    }
}

/// The parts of a table or view, each a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    Columns,
    Keys,
    Indexes,
    Constraints,
    Triggers,
}

impl Part {
    pub fn folder(self) -> &'static str {
        match self {
            Part::Columns => "Columns",
            Part::Keys => "Keys",
            Part::Indexes => "Indexes",
            Part::Constraints => "Constraints",
            Part::Triggers => "Triggers",
        }
    }

    pub fn from_folder(kind: Kind, name: &str) -> Option<Part> {
        kind.parts().iter().copied().find(|p| p.folder().eq_ignore_ascii_case(name))
    }
}

/// A table's or view's script, in its folder.
pub const SCRIPT: &str = "Create.sql";

/// `` `name` ``, with `` ` `` doubled: an identifier in MySQL, whatever
/// the SQL mode.
pub fn quote(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// An account (`ann@%`) as `user` and `host`: split at its last `@`.
pub fn account(name: &str) -> Option<(&str, &str)> {
    name.rsplit_once('@')
}

/// `` `ann`@`%` ``: an account in SHOW and GRANT.
pub fn quoted_account(user: &str, host: &str) -> String {
    format!("{}@{}", quote(user), quote(host))
}

/// `` `db`.`name` ``.
pub fn qualified(db: &str, name: &str) -> String {
    format!("{}.{}", quote(db), quote(name))
}

/// The names in a list of quoted names (`` `id`,`a``b` ``).
pub fn unquote_list(list: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut chars = list.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '`' {
            continue;
        }
        let mut name = String::new();
        while let Some(c) = chars.next() {
            if c == '`' {
                if chars.peek() == Some(&'`') {
                    chars.next();
                    name.push('`');
                } else {
                    break;
                }
            } else {
                name.push(c);
            }
        }
        names.push(name);
    }
    names
}

/// A name as an item's name: `/` (the separator) shown as `∕`.
pub fn item_name(name: &str) -> String {
    name.replace('/', "\u{2215}")
}

/// The name an item's name stands for.
fn from_item_name(name: &str) -> String {
    name.replace('\u{2215}', "/")
}

/// The item name of an object of `kind`: its name, and for `.sql` files
/// the extension.
pub fn object_item(kind: Kind, name: &str) -> String {
    let shown = item_name(name);
    if kind.has_parts() { shown } else { format!("{shown}.sql") }
}

/// `name` without a `.sql` ending (any letter case), if it has one.
pub fn strip_sql(name: &str) -> Option<&str> {
    let stem = name.len().checked_sub(4).filter(|&i| name.is_char_boundary(i) && name[i..].eq_ignore_ascii_case(".sql"))?;
    Some(&name[..stem]).filter(|s| !s.is_empty())
}

/// The path's parts, with `.` and `..` resolved and `base` (if relative)
/// put first, as the user may have typed it.
pub fn segments(path: &str, base: Option<&str>) -> Result<Vec<String>> {
    if path.contains('\0') {
        return Err(Failure::new(code::INVALID_PATH, "A path cannot contain NUL"));
    }
    let combined = if path.is_empty() || path.starts_with('/') { path.to_owned() } else { format!("{}/{path}", base.unwrap_or("/")) };
    let mut parts: Vec<String> = Vec::new();
    for part in combined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part.to_owned()),
        }
    }
    Ok(parts)
}

impl Place {
    /// What `path` (relative to `base`) names. Names are taken as written:
    /// the server says which object they mean (and in what letter case).
    pub fn parse(path: &str, base: Option<&str>) -> Result<Place> {
        let parts = segments(path, base)?;
        let invalid = || Failure::new(code::INVALID_PATH, format!("No such place: {path}"));
        let mut it = parts.iter().map(|p| from_item_name(p));
        let Some(conn) = it.next() else { return Ok(Place::Top) };
        xcmd_plugin_kit::connections::validate_name(&conn).map_err(|_| invalid())?;
        let Some(db) = it.next() else { return Ok(Place::Server { conn }) };
        let Some(kind) = it.next() else { return Ok(Place::Database { conn, db }) };
        let kind = Kind::from_folder(&kind).ok_or_else(invalid)?;
        let Some(object) = it.next() else { return Ok(Place::Kind { conn, db, kind }) };
        let name = if kind.has_parts() { object } else { strip_sql(&object).ok_or_else(invalid)?.to_owned() };
        let Some(part) = it.next() else { return Ok(Place::Object { conn, db, kind, name }) };
        if !kind.has_parts() {
            return Err(invalid());
        }
        if part.eq_ignore_ascii_case(SCRIPT) {
            return if it.next().is_none() { Ok(Place::Script { conn, db, kind, name }) } else { Err(invalid()) };
        }
        let part = Part::from_folder(kind, &part).ok_or_else(invalid)?;
        let Some(member) = it.next() else { return Ok(Place::Part { conn, db, kind, name, part }) };
        if it.next().is_some() {
            return Err(invalid());
        }
        Ok(Place::Member { conn, db, kind, name, part, member })
    }

    /// Its path, as xcmd shows and keeps it.
    pub fn path(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        match self {
            Place::Top => {}
            Place::Server { conn } => parts.push(conn.clone()),
            Place::Database { conn, db } => parts.extend([conn.clone(), item_name(db)]),
            Place::Kind { conn, db, kind } => parts.extend([conn.clone(), item_name(db), kind.folder().into()]),
            Place::Object { conn, db, kind, name } => parts.extend([conn.clone(), item_name(db), kind.folder().into(), object_item(*kind, name)]),
            Place::Script { conn, db, kind, name } => {
                parts.extend([conn.clone(), item_name(db), kind.folder().into(), object_item(*kind, name), SCRIPT.into()])
            }
            Place::Part { conn, db, kind, name, part } => {
                parts.extend([conn.clone(), item_name(db), kind.folder().into(), object_item(*kind, name), part.folder().into()])
            }
            Place::Member { conn, db, kind, name, part, member } => parts.extend([
                conn.clone(),
                item_name(db),
                kind.folder().into(),
                object_item(*kind, name),
                part.folder().into(),
                item_name(member),
            ]),
        }
        if parts.is_empty() { String::new() } else { format!("/{}", parts.join("/")) }
    }

    /// The connection it is in (None at the top).
    pub fn conn(&self) -> Option<&str> {
        match self {
            Place::Top => None,
            Place::Server { conn }
            | Place::Database { conn, .. }
            | Place::Kind { conn, .. }
            | Place::Object { conn, .. }
            | Place::Script { conn, .. }
            | Place::Part { conn, .. }
            | Place::Member { conn, .. } => Some(conn),
        }
    }

    /// The database it is in (None at the top and a server's).
    pub fn database(&self) -> Option<&str> {
        match self {
            Place::Top | Place::Server { .. } => None,
            Place::Database { db, .. }
            | Place::Kind { db, .. }
            | Place::Object { db, .. }
            | Place::Script { db, .. }
            | Place::Part { db, .. }
            | Place::Member { db, .. } => Some(db),
        }
    }
}

/// The parent of a path as [`Place::path`] writes it (None at the top).
pub fn parent(path: &str) -> Option<String> {
    (!path.is_empty()).then(|| path.rsplit_once('/').map_or("", |(p, _)| p).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_quoted_with_backticks() {
        assert_eq!(quote("odd`name"), "`odd``name`");
        assert_eq!(qualified("shop", "a.b"), "`shop`.`a.b`");
        assert_eq!(unquote_list("`id`,`a``b`, `c d`"), ["id", "a`b", "c d"]);
        assert_eq!(strip_sql("refresh.SQL"), Some("refresh"));
        assert_eq!(strip_sql(".sql"), None);
        assert_eq!(account("odd@name@%"), Some(("odd@name", "%")));
        assert_eq!(quoted_account("ann", "%"), "`ann`@`%`");
        assert_eq!(strip_sql("refresh"), None);
    }

    #[test]
    fn paths_name_places_and_are_written_back_the_same() {
        let conn = || "prod".to_owned();
        let db = || "shop".to_owned();
        let customers = || "customers".to_owned();
        for (path, place) in [
            ("", Place::Top),
            ("/prod", Place::Server { conn: conn() }),
            ("/prod/shop", Place::Database { conn: conn(), db: db() }),
            ("/prod/shop/Tables", Place::Kind { conn: conn(), db: db(), kind: Kind::Tables }),
            ("/prod/shop/Tables/customers", Place::Object { conn: conn(), db: db(), kind: Kind::Tables, name: customers() }),
            ("/prod/shop/Tables/customers/Create.sql", Place::Script { conn: conn(), db: db(), kind: Kind::Tables, name: customers() }),
            ("/prod/shop/Tables/customers/Columns", Place::Part { conn: conn(), db: db(), kind: Kind::Tables, name: customers(), part: Part::Columns }),
            (
                "/prod/shop/Tables/customers/Triggers/before∕insert.sql",
                Place::Member { conn: conn(), db: db(), kind: Kind::Tables, name: customers(), part: Part::Triggers, member: "before/insert.sql".into() },
            ),
            ("/prod/shop/Procedures/refresh.sql", Place::Object { conn: conn(), db: db(), kind: Kind::Procedures, name: "refresh".into() }),
            ("/prod/shop/Events/nightly.sql", Place::Object { conn: conn(), db: db(), kind: Kind::Events, name: "nightly".into() }),
            ("/prod/shop/Users/ann@192.168.0.0∕255.255.0.0.sql", Place::Object { conn: conn(), db: db(), kind: Kind::Users, name: "ann@192.168.0.0/255.255.0.0".into() }),
            ("/prod/a∕b", Place::Database { conn: conn(), db: "a/b".into() }),
        ] {
            assert_eq!(Place::parse(path, None).unwrap(), place, "{path}");
            assert_eq!(place.path(), path);
        }
        assert_eq!(Place::parse("../Views", Some("/prod/shop/Tables")).unwrap(), Place::Kind { conn: conn(), db: db(), kind: Kind::Views });
        assert_eq!(Place::parse("/prod//shop/tables/", None).unwrap().path(), "/prod/shop/Tables");
        assert_eq!(Place::parse("/prod/shop/Functions/f.SQL", None).unwrap().path(), "/prod/shop/Functions/f.sql");
        for bad in [
            "/prod/shop/Stuff",
            "/prod/shop/Procedures/refresh",
            "/prod/shop/Procedures/p.sql/Columns",
            "/prod/shop/Views/v/Keys",
            "/prod/shop/Tables/t/Columns/id/more",
        ] {
            assert!(Place::parse(bad, None).is_err(), "{bad}");
        }
        assert_eq!(Place::parse("/prod/shop/Tables/t", None).unwrap().database(), Some("shop"));
        assert_eq!(parent("/prod/shop"), Some("/prod".into()));
        assert_eq!(parent(""), None);
    }
}
