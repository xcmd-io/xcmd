//! The plugin's requests: the saved connections at the top level, then
//! the server's databases and objects, `.sql` scripts to view, rows and
//! the console.

use std::sync::Arc;

use base64::Engine;
use sha2::{Digest, Sha256};
use xcmd_plugin_kit::settings;
use xcmd_plugin_kit::{send, Failure, Job, Plugin, Result};
use xcmd_protocol::{code, op, root, root_icon, ColumnDef, Entry, Kind as ItemKind, NameRules, PluginInfo, Request, Response, Root, RootAction, SortKey, Value, PROTOCOL_VERSION};

use crate::catalog::{self, Cell, Query, Rows, Server};
use crate::connection::{self, Connection, STORE};
use crate::paths::{self, Kind, Part, Place, SCRIPT};
use crate::rows::{self, Plan, Table};

const NEW_CONNECTION: &str = "new-connection";

pub struct MySqlPlugin<S: Server> {
    pub server: S,
}

pub fn info() -> PluginInfo {
    PluginInfo {
        name: "MariaDB / MySQL".into(),
        version: Some(option_env!("XCMD_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")).into()),
        protocol: PROTOCOL_VERSION,
        sep: "/".into(),
        home: String::new(),
        root_name: Some("MariaDB / MySQL".into()),
        root_icon: Some(root_icon::DATABASE.into()),
        // Kinds of objects, a table's parts.
        columns: vec![ColumnDef::new("name", "Name", xcmd_protocol::ColumnType::Name)],
        root_columns: catalog::root_columns(),
        layouts: catalog::layouts(),
        root_item_icon: Some(xcmd_protocol::item_icon::SERVER.into()),
        ops: [op::ROOTS, op::REORDER, op::READ, op::RENAME, op::DELETE, op::ROWS, op::SHELL, op::PROPS, op::SET_PROPS].map(String::from).to_vec(),
        names: NameRules::basic("/"),
        local: false,
        container: None,
        props: connection::declared(),
        package: Some("mysql".into()),
        contribution: Some("servers".into()),
        roles: vec!["filesystem".into()],
        actions: Vec::new(),
    }
}

fn done(id: u64, path: Option<String>, name: Option<String>) {
    let parent = path.as_deref().and_then(paths::parent);
    send(Response::Done { id, path, parent, name });
}

fn location(id: u64, path: &str, layout: Option<&str>) {
    send(Response::Location { id, path: path.to_owned(), parent: paths::parent(path), layout: layout.map(str::to_owned) });
}

fn folder(name: &str) -> Entry {
    Entry { name: name.to_owned(), kind: ItemKind::Dir, hidden: false, link: false, values: Vec::new() }
}

fn not_found(what: String) -> Failure {
    Failure::new(code::NOT_FOUND, what)
}

/// Whether a failure is the server's error `number`.
fn is_error(failure: &Failure, number: u16) -> bool {
    failure.message.ends_with(&format!("(error {number})"))
}

impl<S: Server> Plugin for MySqlPlugin<S> {
    fn program(&self) -> &'static str {
        "xcmd-plugin-mysql"
    }

    fn info(&self) -> PluginInfo {
        info()
    }

    async fn handle(self: Arc<Self>, request: Request, job: Job) -> Result<()> {
        self.request(request, job).await
    }
}

impl<S: Server> MySqlPlugin<S> {
    pub async fn request(&self, request: Request, mut job: Job) -> Result<()> {
        job.check()?;
        let id = request.id();
        let top = |path: &str| Place::parse(path, None).is_ok_and(|p| p == Place::Top);
        match request {
            Request::Roots { .. } => {
                let saved = connection::load()?;
                let items = STORE
                    .in_order(&saved)?
                    .into_iter()
                    .map(|name| {
                        let home = saved.get(&name).map_or_else(String::new, |c| c.database.clone());
                        let place = match home.as_str() {
                            "" => Place::Server { conn: name.clone() },
                            db => Place::Database { conn: name.clone(), db: db.to_owned() },
                        };
                        Root::new(place.path(), name, root::NETWORK)
                    })
                    .collect();
                send(Response::Roots {
                    id,
                    group: "MariaDB / MySQL".into(),
                    path: Some(String::new()),
                    items,
                    actions: vec![RootAction::new(NEW_CONNECTION, "New connection…")],
                });
                done(id, None, None);
                Ok(())
            }
            Request::RootAction { action, .. } if action == NEW_CONNECTION => {
                let name = connection::ask_new(&mut job).await?;
                done(id, Some(Place::Server { conn: name }.path()), None);
                Ok(())
            }
            Request::RootAction { action, .. } => Err(Failure::new(code::UNSUPPORTED, format!("Unknown action {action:?}"))),
            Request::Reorder { path, names, .. } if top(&path) => {
                STORE.reorder::<Connection>(&names)?;
                done(id, Some(String::new()), None);
                Ok(())
            }
            Request::Rename { path, name, to, .. } if top(&path) => {
                STORE.rename(&name, &to)?;
                self.server.forget(&name).await;
                done(id, Some(String::new()), Some(to));
                Ok(())
            }
            Request::Delete { path, names, trash, .. } if top(&path) => {
                if trash {
                    return Err(Failure::new(code::UNSUPPORTED, "Saved connections have no trash"));
                }
                for name in names {
                    job.check()?;
                    let mut saved = connection::load()?;
                    let gone = saved.remove(&name).ok_or_else(|| not_found(format!("There's no connection named “{name}”")))?;
                    STORE.remove(&name)?;
                    // Its password, unless another connection uses it.
                    if !saved.values().any(|c| c.secret() == gone.secret()) {
                        gone.secret().forget().await?;
                    }
                    if let Some(ssh) = &gone.ssh {
                        xcmd_plugin_kit::ssh::tunnel::release(ssh).await?;
                    }
                    self.server.forget(&name).await;
                    send(Response::Item { id, name, to: None });
                }
                done(id, Some(String::new()), None);
                Ok(())
            }
            Request::Props { path, names, .. } => {
                // (What is in a server has none.)
                if top(&path) {
                    settings::show::<Connection>(id, &names)?;
                }
                done(id, None, None);
                Ok(())
            }
            Request::SetProps { path, names, set, .. } if top(&path) => {
                settings::change::<Connection, _>(id, &names, &set, &job, |name| async move { self.server.forget(&name).await }).await?;
                done(id, None, None);
                Ok(())
            }
            Request::SetProps { .. } => Err(Failure::new(code::UNSUPPORTED, "Only saved connections have settings to change here")),
            Request::Reorder { .. } => Err(Failure::new(code::UNSUPPORTED, "Only the saved connections can be reordered")),
            Request::Rename { .. } => Err(Failure::new(code::UNSUPPORTED, "Only saved connections can be renamed here")),
            Request::Delete { .. } => Err(Failure::new(code::UNSUPPORTED, "Only saved connections can be deleted here; dropping objects comes later")),
            Request::Details { path, names, columns, .. } => self.details(&mut job, &path, &names, &columns).await,
            Request::List { path, base, .. } => self.list(&mut job, &path, base.as_deref()).await,
            Request::RowsOpen { path, sort, .. } => self.open_rows(job, &path, &sort).await,
            Request::ShellOpen { path, cols, .. } => {
                crate::console::run(&self.server, job, &path, cols).await?;
                done(id, None, None);
                Ok(())
            }
            Request::Read { path, offset, length, revision, .. } => self.read(&mut job, &path, offset, length, revision).await,
            _ => Err(Failure::new(code::UNSUPPORTED, "MariaDB / MySQL can't do that (yet)")),
        }
    }

    /// The lazy columns: a database's Size, and the Count of each of a
    /// database's kinds or a table's parts (counted from what its listing
    /// shows, so the two agree). Other names and columns have no value.
    async fn details(&self, job: &mut Job, path: &str, names: &[String], columns: &[String]) -> Result<()> {
        let id = job.id;
        let mut items: Vec<xcmd_protocol::DetailItem> = Vec::new();
        let place = Place::parse(path, None).ok();
        let wants = |c: &str| columns.iter().any(|k| k == c);
        match place {
            Some(Place::Server { conn }) if wants(catalog::SIZE) => {
                for name in names {
                    job.check()?;
                    let db = name.replace('\u{2215}', "/");
                    let rows = self.query(job, &conn, Query::DatabaseSize { db }).await?;
                    let size = rows.first().and_then(|r| r.first()).and_then(Cell::int).map_or(Value::Null, Value::Int);
                    items.push(xcmd_protocol::DetailItem { name: name.clone(), values: vec![(catalog::SIZE.into(), size)] });
                }
            }
            Some(Place::Database { conn, db }) if wants(catalog::COUNT) => {
                let db = self.database(job, &conn, &db).await?;
                for name in names {
                    job.check()?;
                    let count = match Kind::from_folder(name) {
                        Some(kind) => Value::Int(self.query(job, &conn, Query::Objects { db: db.clone(), kind }).await?.len() as i64),
                        None => Value::Null,
                    };
                    items.push(xcmd_protocol::DetailItem { name: name.clone(), values: vec![(catalog::COUNT.into(), count)] });
                }
            }
            Some(Place::Object { conn, db, kind, name: object }) if kind.has_parts() && wants(catalog::COUNT) => {
                let db = self.database(job, &conn, &db).await?;
                let table = self.object(job, &conn, &db, kind, &object).await?;
                for name in names {
                    job.check()?;
                    let count = match Part::from_folder(kind, name) {
                        Some(part) => Value::Int(self.part(job, &conn, &db, &table, part).await?.len() as i64),
                        None => Value::Null,
                    };
                    items.push(xcmd_protocol::DetailItem { name: name.clone(), values: vec![(catalog::COUNT.into(), count)] });
                }
            }
            _ => {}
        }
        // Every name answered, so none is asked for again.
        for name in names {
            if !items.iter().any(|i| &i.name == name) {
                items.push(xcmd_protocol::DetailItem { name: name.clone(), values: columns.iter().map(|c| (c.clone(), Value::Null)).collect() });
            }
        }
        send(Response::Details { id, items });
        done(id, None, None);
        Ok(())
    }

    async fn query(&self, job: &mut Job, conn: &str, query: Query) -> Result<Rows> {
        self.server.query(job, conn, &query).await
    }

    /// The database's name as the server has it.
    async fn database(&self, job: &mut Job, conn: &str, db: &str) -> Result<String> {
        let rows = self.query(job, conn, Query::Database { name: db.to_owned() }).await?;
        catalog::found(&rows, db).ok_or_else(|| not_found(format!("There's no database “{db}” on {conn}, or you can't see it")))
    }

    /// The object's name as the server has it.
    async fn object(&self, job: &mut Job, conn: &str, db: &str, kind: Kind, name: &str) -> Result<String> {
        let rows = self.query(job, conn, Query::Object { db: db.to_owned(), kind, name: name.to_owned() }).await?;
        catalog::found(&rows, name).ok_or_else(|| not_found(format!("There's no {} {name} in {db}", kind.keyword().to_lowercase())))
    }

    /// A part of a table. CHECK constraints are asked for as MariaDB keeps
    /// them, then as MySQL does; before MySQL 8.0.16 there are none.
    async fn part(&self, job: &mut Job, conn: &str, db: &str, table: &str, part: Part) -> Result<Rows> {
        let asked = self.query(job, conn, Query::Part { db: db.to_owned(), table: table.to_owned(), part }).await;
        match asked {
            // Unknown column (TABLE_NAME): MySQL's.
            Err(e) if part == Part::Constraints && is_error(&e, 1054) => {
                match self.query(job, conn, Query::ChecksMysql { db: db.to_owned(), table: table.to_owned() }).await {
                    Err(e) if is_error(&e, 1109) => Ok(Vec::new()),
                    rows => rows,
                }
            }
            // Unknown table (CHECK_CONSTRAINTS): MySQL 5.7.
            Err(e) if part == Part::Constraints && is_error(&e, 1109) => Ok(Vec::new()),
            rows => rows,
        }
    }

    async fn list(&self, job: &mut Job, path: &str, base: Option<&str>) -> Result<()> {
        let id = job.id;
        let place = Place::parse(path, base)?;
        let found = place.conn().map(connection::find).transpose()?;
        // The console's terminal: one per connection, a new one when its
        // settings change.
        let shell = found.as_ref().map(|(name, c)| {
            let settings = toml::to_string(c).unwrap_or_default();
            let hash: String = Sha256::digest(settings.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect();
            format!("{name}:{hash}")
        });
        let conn = found.as_ref().map_or("", |(name, _)| name.as_str());
        let (here, layout, items) = match place {
            Place::Top => {
                let saved = connection::load()?;
                let items = STORE
                    .in_order(&saved)?
                    .into_iter()
                    .map(|name| {
                        let c = &saved[&name];
                        Entry {
                            values: vec![Value::Text(c.place()), Value::Text(c.user.clone()), Value::Text(c.database.clone())],
                            ..folder(&name)
                        }
                    })
                    .collect();
                (Place::Top, None, items)
            }
            Place::Server { .. } => {
                let rows = self.query(job, conn, Query::Databases).await?;
                (Place::Server { conn: conn.to_owned() }, Some(catalog::DATABASES), catalog::entries(&rows, catalog::DATABASES, true, ""))
            }
            Place::Database { db, .. } => {
                let db = self.database(job, conn, &db).await?;
                let items = Kind::ALL.iter().map(|k| folder(k.folder())).collect();
                (Place::Database { conn: conn.to_owned(), db }, Some(catalog::DATABASE), items)
            }
            Place::Kind { db, kind, .. } => {
                let db = self.database(job, conn, &db).await?;
                let rows = self.query(job, conn, Query::Objects { db: db.clone(), kind }).await?;
                let layout = catalog::kind_layout(kind);
                (Place::Kind { conn: conn.to_owned(), db, kind }, Some(layout), catalog::entries(&rows, layout, kind.has_parts(), ".sql"))
            }
            Place::Object { db, kind, name, .. } if kind.has_parts() => {
                let db = self.database(job, conn, &db).await?;
                let name = self.object(job, conn, &db, kind, &name).await?;
                let mut items: Vec<Entry> = kind.parts().iter().map(|p| folder(p.folder())).collect();
                items.push(Entry { kind: ItemKind::File, ..folder(SCRIPT) });
                (Place::Object { conn: conn.to_owned(), db, kind, name }, Some(catalog::object_layout(kind)), items)
            }
            Place::Part { db, kind, name, part, .. } => {
                let db = self.database(job, conn, &db).await?;
                let name = self.object(job, conn, &db, kind, &name).await?;
                let rows = self.part(job, conn, &db, &name, part).await?;
                let layout = catalog::part_layout(part);
                let ext = if part == Part::Triggers { ".sql" } else { "" };
                (Place::Part { conn: conn.to_owned(), db, kind, name, part }, Some(layout), catalog::entries(&rows, layout, false, ext))
            }
            Place::Object { .. } | Place::Script { .. } | Place::Member { .. } => {
                return Err(Failure::new(code::INVALID_PATH, format!("{path} is not a folder")));
            }
        };
        let here = here.path();
        location(id, &here, layout);
        send(Response::ShellContext { id, path: here.clone(), key: shell });
        send(Response::Items { id, items });
        done(id, Some(here), None);
        Ok(())
    }

    /// A table's or view's rows, open until the grid closes (see `rows`).
    async fn open_rows(&self, mut job: Job, path: &str, sort: &[SortKey]) -> Result<()> {
        let id = job.id;
        let not_table = || Failure::new(code::UNSUPPORTED, "Only tables and views can be viewed as tables");
        let Place::Object { conn, db, kind, name } = Place::parse(path, None)? else { return Err(not_table()) };
        if !kind.has_parts() {
            return Err(not_table());
        }
        let (conn, _) = connection::find(&conn)?;
        let db = self.database(&mut job, &conn, &db).await?;
        let name = self.object(&mut job, &conn, &db, kind, &name).await?;
        let columns = self.query(&mut job, &conn, Query::GridColumns { db: db.clone(), table: name.clone() }).await?;
        let (indexes, info) = match kind {
            Kind::Tables => (
                self.part(&mut job, &conn, &db, &name, Part::Indexes).await?,
                self.query(&mut job, &conn, Query::TableInfo { db: db.clone(), table: name.clone() }).await?,
            ),
            _ => (Vec::new(), Vec::new()),
        };
        let plan = Plan::new(paths::qualified(&db, &name), &columns, &indexes);
        let info = info.first();
        let rows_estimate = info.and_then(|r| r.first()).and_then(Cell::int);
        let note = rows::locking(info.and_then(|r| r.get(1)).and_then(Cell::text));
        let sql = plan.sql(sort)?;
        send(Response::Schema { id, columns: plan.grid(), rows_estimate: rows_estimate.map(|n| n.max(0) as u64), cells: !plan.key.is_empty(), note: note.clone() });
        rows::serve(&self.server, job, Table { conn, plan, sql, idle: rows::idle_close(note.is_some()) }).await?;
        done(id, None, None);
        Ok(())
    }

    /// The text of the `.sql` file at `place`: what `SHOW CREATE` says,
    /// ready to run again (stored programs between `DELIMITER` lines, as
    /// `mysqldump` writes them).
    async fn script(&self, job: &mut Job, place: Place) -> Result<String> {
        let unsupported = || Failure::new(code::UNSUPPORTED, "Only scripts (.sql files) can be viewed here");
        let (conn, db) = match &place {
            Place::Object { conn, db, .. } | Place::Script { conn, db, .. } | Place::Member { conn, db, .. } => (conn.clone(), db.clone()),
            _ => return Err(unsupported()),
        };
        let conn = connection::find(&conn)?.0;
        let db = self.database(job, &conn, &db).await?;
        let (kind, name, trigger) = match place {
            Place::Object { kind, name, .. } if !kind.has_parts() => (kind, self.object(job, &conn, &db, kind, &name).await?, false),
            Place::Script { kind, name, .. } => (kind, self.object(job, &conn, &db, kind, &name).await?, false),
            Place::Member { kind, name, part: Part::Triggers, member, .. } => {
                let trigger = paths::strip_sql(&member).ok_or_else(unsupported)?;
                let table = self.object(job, &conn, &db, kind, &name).await?;
                let rows = self.query(job, &conn, Query::Trigger { db: db.clone(), table: table.clone(), name: trigger.to_owned() }).await?;
                let trigger = catalog::found(&rows, trigger).ok_or_else(|| not_found(format!("There's no trigger {trigger} on {table}")))?;
                (kind, trigger, true)
            }
            _ => return Err(unsupported()),
        };
        if kind == Kind::Users {
            return self.user_script(job, &conn, &name).await;
        }
        let rows = self.query(job, &conn, Query::Create { db: db.clone(), kind, name: name.clone(), trigger }).await?;
        Ok(script(&db, kind, &name, trigger, &rows))
    }

    /// An account's script: `CREATE USER` and its `GRANT`s, as the server
    /// says; what it won't say (without the privilege, for a role) as a
    /// comment instead.
    async fn user_script(&self, job: &mut Job, conn: &str, name: &str) -> Result<String> {
        let (user, host) = paths::account(name).ok_or_else(|| not_found(format!("“{name}” is no account (user@host)")))?;
        let (user, host) = (user.to_owned(), host.to_owned());
        let mut out = format!("-- user {}\n", paths::quoted_account(&user, &host));
        let statement = |rows: &Rows| rows.first().and_then(|r| r.first()).and_then(Cell::text).map(|s| s.trim_end().to_owned());
        match self.query(job, conn, Query::CreateUser { user: user.clone(), host: host.clone() }).await {
            Ok(rows) => {
                if let Some(create) = statement(&rows) {
                    out.push_str(&format!("{create};\n"));
                }
            }
            Err(e) if e.code == code::CANCELLED => return Err(e),
            Err(e) => out.push_str(&format!("-- CREATE USER can't be shown: {}\n", e.message)),
        }
        match self.query(job, conn, Query::Grants { user, host }).await {
            Ok(rows) => {
                for grant in rows.iter().filter_map(|r| r.first()).filter_map(Cell::text) {
                    out.push_str(&format!("{};\n", grant.trim_end()));
                }
            }
            Err(e) if e.code == code::CANCELLED => return Err(e),
            Err(e) => out.push_str(&format!("-- Its grants can't be shown: {}\n", e.message)),
        }
        Ok(out)
    }

    async fn read(&self, job: &mut Job, path: &str, offset: u64, length: u64, revision: Option<String>) -> Result<()> {
        let id = job.id;
        let place = Place::parse(path, None)?;
        let bytes = self.script(job, place).await?.into_bytes();
        let size = bytes.len() as u64;
        let current: String = Sha256::digest(&bytes).iter().take(12).map(|b| format!("{b:02x}")).collect();
        if length == 0 {
            if offset != 0 || revision.is_some() {
                return Err(Failure::new(code::INVALID_PATH, "A metadata read starts at 0 and has no revision"));
            }
            send(Response::Data { id, size, revision: current, data: String::new() });
        } else {
            if revision.as_deref() != Some(current.as_str()) {
                return Err(Failure::new("changed", "The object changed on the server; open it again"));
            }
            let end = offset.checked_add(length).filter(|&e| e <= size).ok_or_else(|| Failure::new(code::INVALID_PATH, "The range is past the end"))?;
            let data = base64::engine::general_purpose::STANDARD.encode(&bytes[offset as usize..end as usize]);
            send(Response::Data { id, size, revision: current, data });
        }
        done(id, None, None);
        Ok(())
    }
}

/// A script from the rows of `SHOW CREATE`: its statement is in the
/// column named `Create …` (`SQL Original Statement` for triggers), whose
/// place differs by kind.
pub fn script(db: &str, kind: Kind, name: &str, trigger: bool, rows: &Rows) -> String {
    let at = match (trigger, kind) {
        (true, _) => 2,
        (_, Kind::Tables | Kind::Views) => 1,
        (_, Kind::Procedures | Kind::Functions) => 2,
        (_, Kind::Events) => 3,
        (_, Kind::Users) => 0,
    };
    let what = if trigger { "trigger" } else { kind.keyword() };
    let header = format!("-- {} {}\n", what.to_lowercase(), paths::qualified(db, name));
    match rows.first().and_then(|r| r.get(at)).and_then(Cell::text) {
        None => format!("{header}-- Its definition can't be shown: it takes being its definer, or the SHOW_ROUTINE (or SELECT on mysql.proc) privilege.\n"),
        Some(sql) if trigger || !kind.has_parts() => format!("{header}DELIMITER ;;\n{};;\nDELIMITER ;\n", sql.trim_end()),
        Some(sql) => format!("{header}{};\n", sql.trim_end()),
    }
}
