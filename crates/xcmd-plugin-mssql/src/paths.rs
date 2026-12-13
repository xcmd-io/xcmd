//! Paths: `/<connection>/<database>/<kind>/<object>[/<part>[/<member>]]`.
//!
//! * `""`: the saved connections.
//! * `/prod`: its databases. `/prod/Sales`: the kinds of objects in it
//!   (Tables, Views, Procedures…).
//! * `/prod/Sales/Tables/dbo.Customers`: a table or view is a folder
//!   holding its parts (Columns, Keys, Indexes…) and `Create.sql`; other
//!   objects are `.sql` files (`dbo.usp_Refresh.sql`).
//!
//! Objects are named `schema.name`, each part in brackets only when it
//! needs them (`[my.schema].[odd]]name]`). A `/` in a name is shown as `∕`
//! (U+2215), since `/` separates the path.

use xcmd_protocol::code;
use xcmd_plugin_kit::{Failure, Result};

/// What a path names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    Top,
    Server { conn: String },
    Database { conn: String, db: String },
    Kind { conn: String, db: String, kind: Kind },
    /// A table or view (a folder), or another object's `.sql` file.
    Object { conn: String, db: String, kind: Kind, name: ObjName },
    /// A table's or view's `Create.sql`.
    Script { conn: String, db: String, kind: Kind, name: ObjName },
    Part { conn: String, db: String, kind: Kind, name: ObjName, part: Part },
    /// An item of a part (a column, an index, a trigger's `.sql`).
    Member { conn: String, db: String, kind: Kind, name: ObjName, part: Part, member: String },
}

/// The kinds of objects in a database, each a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Tables,
    Views,
    Procedures,
    Functions,
    Synonyms,
    Types,
    Schemas,
    Users,
}

impl Kind {
    /// In the order SSMS shows them: Tables, Views, Synonyms, then
    /// Programmability's, then Security's.
    pub const ALL: [Kind; 8] =
        [Kind::Tables, Kind::Views, Kind::Synonyms, Kind::Procedures, Kind::Functions, Kind::Types, Kind::Users, Kind::Schemas];

    pub fn folder(self) -> &'static str {
        match self {
            Kind::Tables => "Tables",
            Kind::Views => "Views",
            Kind::Procedures => "Procedures",
            Kind::Functions => "Functions",
            Kind::Synonyms => "Synonyms",
            Kind::Types => "Types",
            Kind::Schemas => "Schemas",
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

    /// Its objects are named `schema.name` (else just `name`).
    pub fn in_schema(self) -> bool {
        !matches!(self, Kind::Schemas | Kind::Users)
    }

    /// The parts of its objects, in the order they are listed (SSMS's).
    pub fn parts(self) -> &'static [Part] {
        match self {
            Kind::Tables => &[Part::Columns, Part::Keys, Part::Constraints, Part::Triggers, Part::Indexes],
            Kind::Views => &[Part::Columns, Part::Triggers, Part::Indexes],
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

    fn from_folder(kind: Kind, name: &str) -> Option<Part> {
        kind.parts().iter().copied().find(|p| p.folder().eq_ignore_ascii_case(name))
    }
}

/// A table's or view's script, in its folder.
pub const SCRIPT: &str = "Create.sql";

/// An object's name: `schema` for objects in one (None for schemas and
/// users), and its own.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ObjName {
    pub schema: Option<String>,
    pub name: String,
}

impl ObjName {
    pub fn new(schema: Option<&str>, name: &str) -> Self {
        Self { schema: schema.map(str::to_owned), name: name.to_owned() }
    }

    /// As shown: `dbo.Customers`, `[my.schema].[a]]b]` (before `/` is
    /// replaced by `∕`).
    pub fn display(&self) -> String {
        match &self.schema {
            Some(schema) => format!("{}.{}", bracket_if_needed(schema), bracket_if_needed(&self.name)),
            None => self.name.clone(),
        }
    }

    /// As T-SQL names it: `[dbo].[Customers]`.
    pub fn quoted(&self) -> String {
        match &self.schema {
            Some(schema) => format!("{}.{}", quote(schema), quote(&self.name)),
            None => quote(&self.name),
        }
    }

    /// Reads what [`ObjName::display`] writes; in a schema (`in_schema`),
    /// a name without a schema is refused.
    pub fn parse(text: &str, in_schema: bool) -> Result<ObjName> {
        let invalid = || Failure::new(code::INVALID_PATH, format!("“{text}” is not an object name (schema.name)"));
        if !in_schema {
            return if text.is_empty() { Err(invalid()) } else { Ok(ObjName::new(None, text)) };
        }
        let (schema, rest) = part(text).ok_or_else(invalid)?;
        let rest = rest.strip_prefix('.').ok_or_else(invalid)?;
        // The name: bracketed, or (typed by hand) everything left, dots too.
        let name = if rest.starts_with('[') {
            match part(rest) {
                Some((name, "")) => name,
                _ => return Err(invalid()),
            }
        } else {
            rest.to_owned()
        };
        if schema.is_empty() || name.is_empty() {
            return Err(invalid());
        }
        Ok(ObjName { schema: Some(schema), name })
    }
}

/// The first part of `text` (bracketed, or up to a dot) and what follows.
fn part(text: &str) -> Option<(String, &str)> {
    if let Some(inner) = text.strip_prefix('[') {
        let mut out = String::new();
        let mut chars = inner.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c == ']' {
                if chars.peek().is_some_and(|(_, n)| *n == ']') {
                    chars.next();
                    out.push(']');
                } else {
                    return Some((out, &inner[i + 1..]));
                }
            } else {
                out.push(c);
            }
        }
        None
    } else {
        let end = text.find('.').unwrap_or(text.len());
        Some((text[..end].to_owned(), &text[end..]))
    }
}

/// `[name]`, with `]` doubled: an identifier in T-SQL.
pub fn quote(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// `name`, or `[name]` if it holds what would make it ambiguous.
fn bracket_if_needed(name: &str) -> String {
    let needs = name.is_empty() || name.contains(['.', '[', ']']) || name.starts_with(' ') || name.ends_with(' ');
    if needs { quote(name) } else { name.to_owned() }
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
pub fn object_item(kind: Kind, name: &ObjName) -> String {
    let shown = item_name(&name.display());
    if kind.has_parts() { shown } else { format!("{shown}.sql") }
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
        let object = if kind.has_parts() {
            object
        } else {
            let stem = object.len().checked_sub(4).filter(|&i| object.is_char_boundary(i) && object[i..].eq_ignore_ascii_case(".sql"));
            object[..stem.ok_or_else(invalid)?].to_owned()
        };
        let name = ObjName::parse(&object, kind.in_schema())?;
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
            Place::Object { conn, db, kind, name } => {
                parts.extend([conn.clone(), item_name(db), kind.folder().into(), object_item(*kind, name)])
            }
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
}

/// The parent of a path as [`Place::path`] writes it (None at the top).
pub fn parent(path: &str) -> Option<String> {
    (!path.is_empty()).then(|| path.rsplit_once('/').map_or("", |(p, _)| p).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(schema: &str, name: &str) -> ObjName {
        ObjName::new(Some(schema), name)
    }

    #[test]
    fn object_names_are_bracketed_only_when_needed() {
        for (obj, shown) in [
            (name("dbo", "Customers"), "dbo.Customers"),
            (name("my.schema", "t"), "[my.schema].t"),
            (name("dbo", "odd]name"), "dbo.[odd]]name]"),
            (name("dbo", "a.b"), "dbo.[a.b]"),
            (name("dbo", " padded"), "dbo.[ padded]"),
        ] {
            assert_eq!(obj.display(), shown);
            assert_eq!(ObjName::parse(shown, true).unwrap(), obj, "{shown}");
        }
        assert_eq!(name("dbo", "x]").quoted(), "[dbo].[x]]]");
        // Typed by hand: the name is the rest, dots and all.
        assert_eq!(ObjName::parse("dbo.a.b", true).unwrap(), name("dbo", "a.b"));
        assert_eq!(ObjName::parse("[dbo].[Customers]", true).unwrap(), name("dbo", "Customers"));
        for bad in ["Customers", ".x", "dbo.", "[dbo.x", "[dbo].[x]y"] {
            assert!(ObjName::parse(bad, true).is_err(), "{bad}");
        }
        assert_eq!(ObjName::parse("sales", false).unwrap(), ObjName::new(None, "sales"));
    }

    #[test]
    fn paths_name_places_and_are_written_back_the_same() {
        let conn = || "prod".to_owned();
        let db = || "Sales".to_owned();
        let customers = || name("dbo", "Customers");
        for (path, place) in [
            ("", Place::Top),
            ("/prod", Place::Server { conn: conn() }),
            ("/prod/Sales", Place::Database { conn: conn(), db: db() }),
            ("/prod/Sales/Tables", Place::Kind { conn: conn(), db: db(), kind: Kind::Tables }),
            ("/prod/Sales/Tables/dbo.Customers", Place::Object { conn: conn(), db: db(), kind: Kind::Tables, name: customers() }),
            ("/prod/Sales/Tables/dbo.Customers/Create.sql", Place::Script { conn: conn(), db: db(), kind: Kind::Tables, name: customers() }),
            (
                "/prod/Sales/Tables/dbo.Customers/Columns",
                Place::Part { conn: conn(), db: db(), kind: Kind::Tables, name: customers(), part: Part::Columns },
            ),
            (
                "/prod/Sales/Tables/dbo.Customers/Triggers/trg∕audit.sql",
                Place::Member { conn: conn(), db: db(), kind: Kind::Tables, name: customers(), part: Part::Triggers, member: "trg/audit.sql".into() },
            ),
            ("/prod/Sales/Procedures/dbo.usp_Refresh.sql", Place::Object { conn: conn(), db: db(), kind: Kind::Procedures, name: name("dbo", "usp_Refresh") }),
            ("/prod/Sales/Schemas/sales.sql", Place::Object { conn: conn(), db: db(), kind: Kind::Schemas, name: ObjName::new(None, "sales") }),
            ("/prod/a∕b", Place::Database { conn: conn(), db: "a/b".into() }),
        ] {
            assert_eq!(Place::parse(path, None).unwrap(), place, "{path}");
            assert_eq!(place.path(), path);
        }
        // As typed: relative, `..`, other letter case for kinds and parts.
        assert_eq!(Place::parse("../Views", Some("/prod/Sales/Tables")).unwrap(), Place::Kind { conn: conn(), db: db(), kind: Kind::Views });
        assert_eq!(Place::parse("/prod//Sales/tables/", None).unwrap().path(), "/prod/Sales/Tables");
        assert_eq!(
            Place::parse("/prod/Sales/Procedures/dbo.usp_Refresh.SQL", None).unwrap().path(),
            "/prod/Sales/Procedures/dbo.usp_Refresh.sql"
        );
        for bad in [
            "/prod/Sales/Stuff",
            "/prod/Sales/Procedures/dbo.usp_Refresh",
            "/prod/Sales/Procedures/dbo.p.sql/Columns",
            "/prod/Sales/Views/dbo.v/Keys",
            "/prod/Sales/Tables/dbo.t/Columns/Id/more",
            "/prod/Sales/Tables/Customers",
        ] {
            assert!(Place::parse(bad, None).is_err(), "{bad}");
        }
        assert_eq!(parent("/prod/Sales"), Some("/prod".into()));
        assert_eq!(parent("/prod"), Some(String::new()));
        assert_eq!(parent(""), None);
    }
}
