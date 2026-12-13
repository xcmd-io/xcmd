//! Scripts (`.sql` files): a table's `CREATE TABLE` built from the
//! catalog, and the definitions of other objects.

use crate::catalog::{Cell, Rows};
use crate::paths::{quote, ObjName};

fn text(row: &[Cell], i: usize) -> Option<&str> {
    row.get(i).and_then(Cell::text)
}

fn flag(row: &[Cell], i: usize) -> bool {
    row.get(i).is_some_and(Cell::flag)
}

/// `CREATE TABLE` for `table` (or `CREATE TYPE … AS TABLE`, given
/// `header`), from the rows of its Columns, Keys, Indexes and Constraints,
/// then its other indexes. Their columns (see `catalog::part_sql`):
///
/// * Columns: 1 name, 3 position, 4 type, 5 null, 6 default, 7 identity or
///   computed expression, 8 default's name, 9 collation, 10 computed.
/// * Keys: 1 name, 6 kind (PK, UQ, F), 7 clustered, 8 columns, 9
///   referenced table, 10 its columns, 11 on delete, 12 on update.
/// * Indexes: 1 name, 3 type, 8 type id, 9 unique, 10 from a constraint,
///   11 key columns, 12 included columns, 13 filter.
/// * Constraints: 1 name, 3 type, 5 definition.
pub fn table(header: &str, table: &ObjName, columns: &Rows, keys: &Rows, indexes: &Rows, constraints: &Rows) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut by_position: Vec<&Vec<Cell>> = columns.iter().collect();
    by_position.sort_by_key(|r| r.get(3).and_then(Cell::int).unwrap_or(0));
    for c in by_position {
        let Some(name) = text(c, 1) else { continue };
        let mut line = quote(name);
        // A computed column: its expression is all there is.
        let computed = flag(c, 10);
        if computed {
            line.push(' ');
            line.push_str(text(c, 7).unwrap_or_default());
        } else {
            line.push(' ');
            line.push_str(text(c, 4).unwrap_or("sql_variant"));
            if let Some(collation) = text(c, 9) {
                line.push_str(&format!(" COLLATE {collation}"));
            }
            if let Some(identity) = text(c, 7) {
                line.push(' ');
                line.push_str(identity);
            }
            line.push(' ');
            line.push_str(text(c, 5).unwrap_or("NULL"));
            if let Some(default) = text(c, 6) {
                match text(c, 8) {
                    Some(name) => line.push_str(&format!(" CONSTRAINT {} DEFAULT {default}", quote(name))),
                    None => line.push_str(&format!(" DEFAULT {default}")),
                }
            }
        }
        lines.push(line);
    }
    for k in keys {
        let (Some(name), Some(kind)) = (text(k, 1), text(k, 6)) else { continue };
        let columns = text(k, 8).unwrap_or_default();
        lines.push(match kind.trim() {
            "F" => {
                let mut line = format!(
                    "CONSTRAINT {} FOREIGN KEY ({columns}) REFERENCES {} ({})",
                    quote(name),
                    text(k, 9).unwrap_or_default(),
                    text(k, 10).unwrap_or_default()
                );
                for (i, on) in [(11, "DELETE"), (12, "UPDATE")] {
                    if let Some(action) = text(k, i).filter(|a| *a != "NO_ACTION") {
                        line.push_str(&format!(" ON {on} {}", action.replace('_', " ")));
                    }
                }
                line
            }
            kind => format!(
                "CONSTRAINT {} {} {} ({columns})",
                quote(name),
                if kind == "PK" { "PRIMARY KEY" } else { "UNIQUE" },
                if flag(k, 7) { "CLUSTERED" } else { "NONCLUSTERED" }
            ),
        });
    }
    for c in constraints.iter().filter(|c| text(c, 3) == Some("CHECK")) {
        if let (Some(name), Some(definition)) = (text(c, 1), text(c, 5)) {
            lines.push(format!("CONSTRAINT {} CHECK {definition}", quote(name)));
        }
    }
    let mut out = format!("{header} (\n    {}\n);\n", lines.join(",\n    "));
    // Indexes not made by a key constraint.
    for i in indexes.iter().filter(|i| !flag(i, 10)) {
        let Some(name) = text(i, 1) else { continue };
        let kind = i.get(8).and_then(Cell::int).unwrap_or(0);
        let shape = match kind {
            1 => "CLUSTERED",
            2 => "NONCLUSTERED",
            _ => {
                out.push_str(&format!("-- Index {} ({}) isn't scripted here.\n", quote(name), text(i, 3).unwrap_or("other")));
                continue;
            }
        };
        out.push_str(&format!(
            "CREATE {}{shape} INDEX {} ON {} ({})",
            if flag(i, 9) { "UNIQUE " } else { "" },
            quote(name),
            table.quoted(),
            text(i, 11).unwrap_or_default()
        ));
        if let Some(included) = text(i, 12) {
            out.push_str(&format!(" INCLUDE ({included})"));
        }
        if let Some(filter) = text(i, 13) {
            out.push_str(&format!(" WHERE {filter}"));
        }
        out.push_str(";\n");
    }
    out
}

/// A module's (view's, procedure's…) definition as stored, or why there
/// is none.
pub fn definition(name: &ObjName, rows: &Rows) -> String {
    match rows.first() {
        Some(row) => match text(row, 0) {
            Some(definition) => definition.to_owned(),
            None => format!("-- The definition of {} is encrypted.\n", name.quoted()),
        },
        None => format!("-- {} has no T-SQL definition (a CLR or system object).\n", name.quoted()),
    }
}

pub fn synonym(name: &ObjName, rows: &Rows) -> String {
    let target = rows.first().and_then(|r| text(r, 0)).unwrap_or_default();
    format!("CREATE SYNONYM {} FOR {target};\n", name.quoted())
}

/// An alias type (`CREATE TYPE … FROM`); table types are scripted by the
/// caller from their columns.
pub fn alias_type(name: &ObjName, rows: &Rows) -> String {
    let row = rows.first().map(Vec::as_slice).unwrap_or_default();
    let base = text(row, 0).unwrap_or("sql_variant");
    let null = if flag(row, 1) { "NULL" } else { "NOT NULL" };
    format!("CREATE TYPE {} FROM {base} {null};\n", name.quoted())
}

pub fn schema(name: &ObjName, rows: &Rows) -> String {
    match rows.first().and_then(|r| text(r, 0)) {
        Some(owner) => format!("CREATE SCHEMA {} AUTHORIZATION {};\n", quote(&name.name), quote(owner)),
        None => format!("CREATE SCHEMA {};\n", quote(&name.name)),
    }
}

/// A database user (`type, login, default schema, authentication`).
pub fn user(name: &ObjName, rows: &Rows) -> String {
    let row = rows.first().map(Vec::as_slice).unwrap_or_default();
    let user = quote(&name.name);
    let with_schema = |s: String| match text(row, 2) {
        Some(schema) => format!("{s} WITH DEFAULT_SCHEMA = {};\n", quote(schema)),
        None => format!("{s};\n"),
    };
    match (text(row, 0).map(str::trim), text(row, 1), text(row, 3)) {
        (Some("E" | "X"), ..) => with_schema(format!("CREATE USER {user} FROM EXTERNAL PROVIDER")),
        (Some("S"), _, Some("NONE")) => with_schema(format!("CREATE USER {user} WITHOUT LOGIN")),
        (Some("S"), _, Some("DATABASE")) => format!("-- {user} is a contained database user with a password, which can't be scripted.\n"),
        (Some("S" | "U" | "G"), Some(login), _) => with_schema(format!("CREATE USER {user} FOR LOGIN {}", quote(login))),
        _ => format!("-- {user} (mapped to a certificate or key, or to no login) isn't scripted here.\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    #[test]
    fn create_table_from_the_catalog() {
        let n = Cell::Null;
        let no = Cell::Bool(false);
        let yes = Cell::Bool(true);
        // NULL, name, hidden, position, type, null, default, extra, default name, collation, computed
        let columns = vec![
            vec![n.clone(), t("Name"), no.clone(), Cell::Int(2), t("nvarchar(200)"), t("NULL"), t("(N'x')"), n.clone(), t("DF_Name"), t("Latin1_General_BIN"), no.clone()],
            vec![n.clone(), t("Id"), no.clone(), Cell::Int(1), t("int"), t("NOT NULL"), n.clone(), t("IDENTITY(1,1)"), n.clone(), n.clone(), no.clone()],
            vec![n.clone(), t("Total"), no.clone(), Cell::Int(3), t("int"), t("NULL"), n.clone(), t("AS ([Id]*(2)) PERSISTED"), n.clone(), n.clone(), yes.clone()],
        ];
        // NULL, name, hidden, type, columns, references, kind, clustered, quoted, ref table, ref columns, on delete, on update
        let keys = vec![
            vec![n.clone(), t("PK_T"), no.clone(), t("PRIMARY KEY"), t("Id"), n.clone(), t("PK"), yes.clone(), t("[Id]"), n.clone(), n.clone(), n.clone(), n.clone()],
            vec![
                n.clone(), t("FK_T_Owner"), no.clone(), t("FOREIGN KEY"), t("Name"), t("dbo.Owners (Name)"), t("F"), no.clone(), t("[Name]"),
                t("[dbo].[Owners]"), t("[Name]"), t("CASCADE"), t("NO_ACTION"),
            ],
        ];
        // NULL, name, hidden, type, unique, columns, included, size, type id, unique, constraint, quoted key, quoted included, filter
        let indexes = vec![
            vec![n.clone(), t("PK_T"), no.clone(), t("clustered"), t("primary key"), t("Id"), n.clone(), Cell::Int(0), Cell::Int(1), yes.clone(), yes.clone(), t("[Id]"), n.clone(), n.clone()],
            vec![
                n.clone(), t("IX_Name"), no.clone(), t("nonclustered"), t(""), t("Name DESC"), t("Total"), Cell::Int(0), Cell::Int(2), no.clone(), no.clone(),
                t("[Name] DESC"), t("[Total]"), t("([Name] IS NOT NULL)"),
            ],
            vec![n.clone(), t("CCI"), no.clone(), t("nonclustered columnstore"), t(""), n.clone(), n.clone(), Cell::Int(0), Cell::Int(6), no.clone(), no.clone(), n.clone(), n.clone(), n.clone()],
        ];
        let constraints = vec![
            vec![n.clone(), t("CK_Total"), no.clone(), t("CHECK"), t("Total"), t("([Total]>(0))")],
            vec![n.clone(), t("DF_Name"), no.clone(), t("DEFAULT"), t("Name"), t("(N'x')")],
        ];
        let name = ObjName::new(Some("dbo"), "T");
        let script = table("CREATE TABLE [dbo].[T]", &name, &columns, &keys, &indexes, &constraints);
        assert_eq!(
            script,
            "CREATE TABLE [dbo].[T] (\n    \
[Id] int IDENTITY(1,1) NOT NULL,\n    \
[Name] nvarchar(200) COLLATE Latin1_General_BIN NULL CONSTRAINT [DF_Name] DEFAULT (N'x'),\n    \
[Total] AS ([Id]*(2)) PERSISTED,\n    \
CONSTRAINT [PK_T] PRIMARY KEY CLUSTERED ([Id]),\n    \
CONSTRAINT [FK_T_Owner] FOREIGN KEY ([Name]) REFERENCES [dbo].[Owners] ([Name]) ON DELETE CASCADE,\n    \
CONSTRAINT [CK_Total] CHECK ([Total]>(0))\n);\n\
CREATE NONCLUSTERED INDEX [IX_Name] ON [dbo].[T] ([Name] DESC) INCLUDE ([Total]) WHERE ([Name] IS NOT NULL);\n\
-- Index [CCI] (nonclustered columnstore) isn't scripted here.\n"
        );
    }

    #[test]
    fn other_scripts() {
        let name = ObjName::new(Some("dbo"), "v");
        assert_eq!(definition(&name, &vec![vec![t("CREATE VIEW v AS SELECT 1")]]), "CREATE VIEW v AS SELECT 1");
        assert_eq!(definition(&name, &vec![vec![Cell::Null]]), "-- The definition of [dbo].[v] is encrypted.\n");
        assert_eq!(synonym(&name, &vec![vec![t("[other].[dbo].[t]")]]), "CREATE SYNONYM [dbo].[v] FOR [other].[dbo].[t];\n");
        assert_eq!(alias_type(&ObjName::new(Some("dbo"), "Phone"), &vec![vec![t("varchar(20)"), Cell::Bool(false)]]), "CREATE TYPE [dbo].[Phone] FROM varchar(20) NOT NULL;\n");
        let sales = ObjName::new(None, "sales");
        assert_eq!(schema(&sales, &vec![vec![t("dbo")]]), "CREATE SCHEMA [sales] AUTHORIZATION [dbo];\n");
        let ann = ObjName::new(None, "ann");
        assert_eq!(user(&ann, &vec![vec![t("S"), t("ann_login"), t("sales"), t("INSTANCE")]]), "CREATE USER [ann] FOR LOGIN [ann_login] WITH DEFAULT_SCHEMA = [sales];\n");
        assert_eq!(user(&ann, &vec![vec![t("S"), Cell::Null, Cell::Null, t("NONE")]]), "CREATE USER [ann] WITHOUT LOGIN;\n");
        assert_eq!(user(&ann, &vec![vec![t("E"), Cell::Null, Cell::Null, t("EXTERNAL")]]), "CREATE USER [ann] FROM EXTERNAL PROVIDER;\n");
    }
}
