//! The plugin's requests: the saved connections at the top level, then
//! the server's databases and objects, and `.sql` scripts to view.

use std::sync::Arc;

use base64::Engine;
use sha2::{Digest, Sha256};
use xcmd_plugin_kit::settings;
use xcmd_plugin_kit::{send, Failure, Job, Plugin, Result};
use xcmd_protocol::{code, op, root, root_icon, ColumnDef, Entry, Kind as ItemKind, NameRules, PluginInfo, Request, Response, Root, RootAction, SortKey, Value, PROTOCOL_VERSION};

use crate::catalog::{self, Cell, Query, Rows, Server};
use crate::connection::{self, Connection, STORE};
use crate::paths::{self, Kind, ObjName, Part, Place, SCRIPT};
use crate::rows::{self, Plan, Table};
use crate::script;

const NEW_CONNECTION: &str = "new-connection";

pub struct Mssql<S: Server> {
    pub server: S,
}

pub fn info() -> PluginInfo {
    PluginInfo {
        name: "SQL Server".into(),
        version: Some(option_env!("XCMD_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")).into()),
        protocol: PROTOCOL_VERSION,
        sep: "/".into(),
        home: String::new(),
        root_name: Some("SQL Server".into()),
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
        package: Some("mssql".into()),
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

impl<S: Server> Plugin for Mssql<S> {
    fn program(&self) -> &'static str {
        "xcmd-plugin-mssql"
    }

    fn info(&self) -> PluginInfo {
        info()
    }

    async fn handle(self: Arc<Self>, request: Request, job: Job) -> Result<()> {
        self.request(request, job).await
    }
}

impl<S: Server> Mssql<S> {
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
                    group: "SQL Server".into(),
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
            _ => Err(Failure::new(code::UNSUPPORTED, "SQL Server can't do that (yet)")),
        }
    }

    /// The Count column: how many objects each of a database's kinds, or a
    /// table's parts, holds; counted from what listing it shows, so the two
    /// agree. Other names and columns have no value.
    async fn details(&self, job: &mut Job, path: &str, names: &[String], columns: &[String]) -> Result<()> {
        let id = job.id;
        let mut items: Vec<xcmd_protocol::DetailItem> = Vec::new();
        let counted = columns.iter().any(|c| c == catalog::COUNT);
        let place = if counted { Place::parse(path, None).ok() } else { None };
        match place {
            Some(Place::Database { conn, db }) => {
                let db = self.database(job, &conn, &db).await?;
                for name in names {
                    job.check()?;
                    let count = match Kind::from_folder(name) {
                        Some(kind) => Value::Int(self.query(job, &conn, Some(&db), Query::Objects { kind }).await?.len() as i64),
                        None => Value::Null,
                    };
                    items.push(xcmd_protocol::DetailItem { name: name.clone(), values: vec![(catalog::COUNT.into(), count)] });
                }
            }
            Some(Place::Object { conn, db, kind, name: object }) if kind.has_parts() => {
                let db = self.database(job, &conn, &db).await?;
                let (object, _) = self.object(job, &conn, &db, kind, &object).await?;
                for name in names {
                    job.check()?;
                    let count = match kind.parts().iter().copied().find(|p| p.folder().eq_ignore_ascii_case(name)) {
                        Some(part) => Value::Int(self.query(job, &conn, Some(&db), Query::Part { part, id: object }).await?.len() as i64),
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

    async fn query(&self, job: &mut Job, conn: &str, db: Option<&str>, query: Query) -> Result<Rows> {
        self.server.query(job, conn, db, &query).await
    }

    /// The database's name as the server has it.
    async fn database(&self, job: &mut Job, conn: &str, db: &str) -> Result<String> {
        let rows = self.query(job, conn, None, Query::Database { name: db.to_owned() }).await?;
        rows.first()
            .and_then(|r| r.first())
            .and_then(Cell::text)
            .map(str::to_owned)
            .ok_or_else(|| not_found(format!("There's no database “{db}” on {conn}, or you can't see it")))
    }

    /// The object's id and name as the server has it.
    async fn object(&self, job: &mut Job, conn: &str, db: &str, kind: Kind, name: &ObjName) -> Result<(i64, ObjName)> {
        let rows = self.query(job, conn, Some(db), Query::Object { kind, name: name.clone() }).await?;
        catalog::found(&rows).ok_or_else(|| not_found(format!("There's no {} {} in {db}", kind.folder().to_lowercase(), name.display())))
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
                            values: vec![Value::Text(c.place()), Value::Text(c.sign_in_label()), Value::Text(c.database.clone())],
                            ..folder(&name)
                        }
                    })
                    .collect();
                (Place::Top, None, items)
            }
            Place::Server { .. } => {
                let rows = match self.query(job, conn, None, Query::Databases { sizes: true }).await {
                    // Azure SQL Database has no sys.master_files.
                    Err(e) if e.message.contains("error 208") => self.query(job, conn, None, Query::Databases { sizes: false }).await?,
                    rows => rows?,
                };
                (Place::Server { conn: conn.to_owned() }, Some(catalog::DATABASES), catalog::entries(&rows, catalog::DATABASES, true, ""))
            }
            Place::Database { db, .. } => {
                let db = self.database(job, conn, &db).await?;
                let items = Kind::ALL.iter().map(|k| folder(k.folder())).collect();
                (Place::Database { conn: conn.to_owned(), db }, Some(catalog::DATABASE), items)
            }
            Place::Kind { db, kind, .. } => {
                let db = self.database(job, conn, &db).await?;
                let rows = self.query(job, conn, Some(&db), Query::Objects { kind }).await?;
                let layout = catalog::kind_layout(kind);
                (Place::Kind { conn: conn.to_owned(), db, kind }, Some(layout), catalog::entries(&rows, layout, kind.has_parts(), ".sql"))
            }
            Place::Object { db, kind, name, .. } if kind.has_parts() => {
                let db = self.database(job, conn, &db).await?;
                let (_, name) = self.object(job, conn, &db, kind, &name).await?;
                let mut items: Vec<Entry> = kind.parts().iter().map(|p| folder(p.folder())).collect();
                items.push(Entry { kind: ItemKind::File, ..folder(SCRIPT) });
                (Place::Object { conn: conn.to_owned(), db, kind, name }, Some(catalog::object_layout(kind)), items)
            }
            Place::Part { db, kind, name, part, .. } => {
                let db = self.database(job, conn, &db).await?;
                let (object, name) = self.object(job, conn, &db, kind, &name).await?;
                let rows = self.query(job, conn, Some(&db), Query::Part { part, id: object }).await?;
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
        let (conn, connection) = connection::find(&conn)?;
        let db = self.database(&mut job, &conn, &db).await?;
        let (object, name) = self.object(&mut job, &conn, &db, kind, &name).await?;
        let in_db = Some(db.as_str());
        let columns = self.query(&mut job, &conn, in_db, Query::GridColumns { id: object }).await?;
        let indexes = self.query(&mut job, &conn, in_db, Query::Part { part: Part::Indexes, id: object }).await?;
        let plan = Plan::new(name.quoted(), &columns, &indexes);
        let flags = self.query(&mut job, &conn, in_db, Query::Isolation).await?;
        let (level, note) = rows::isolation(connection.grid_isolation, &flags);
        let rows_estimate = match kind {
            Kind::Tables => self.query(&mut job, &conn, in_db, Query::RowCount { id: object }).await?.first().and_then(|r| r.first()).and_then(Cell::int),
            _ => None,
        };
        let sql = plan.sql(sort, level)?;
        send(Response::Schema { id, columns: plan.grid(), rows_estimate: rows_estimate.map(|n| n.max(0) as u64), cells: !plan.key.is_empty(), note });
        rows::serve(&self.server, job, Table { conn, db, plan, sql, idle: rows::idle_close(connection.grid_isolation) }).await?;
        done(id, None, None);
        Ok(())
    }

    /// The text of the `.sql` file at `place`.
    async fn script(&self, job: &mut Job, place: Place) -> Result<String> {
        let unsupported = || Failure::new(code::UNSUPPORTED, "Only scripts (.sql files) can be viewed here");
        let (conn, db) = match &place {
            Place::Object { conn, db, .. } | Place::Script { conn, db, .. } | Place::Member { conn, db, .. } => (conn.clone(), db.clone()),
            _ => return Err(unsupported()),
        };
        let conn = connection::find(&conn)?.0;
        let db = self.database(job, &conn, &db).await?;
        let (conn, db) = (conn.as_str(), Some(db.as_str()));
        let db_name = db.unwrap_or_default();
        match place {
            Place::Object { kind, name, .. } if !kind.has_parts() => {
                let (id, name) = self.object(job, conn, db_name, kind, &name).await?;
                Ok(match kind {
                    Kind::Procedures | Kind::Functions => script::definition(&name, &self.query(job, conn, db, Query::Definition { id }).await?),
                    Kind::Synonyms => script::synonym(&name, &self.query(job, conn, db, Query::Synonym { id }).await?),
                    Kind::Schemas => script::schema(&name, &self.query(job, conn, db, Query::Schema { id }).await?),
                    Kind::Users => script::user(&name, &self.query(job, conn, db, Query::User { id }).await?),
                    Kind::Types => {
                        let rows = self.query(job, conn, db, Query::Type { id }).await?;
                        let table = rows.first().and_then(|r| r.get(3)).and_then(Cell::int);
                        match table {
                            Some(table) => self.table(job, conn, db_name, &format!("CREATE TYPE {} AS TABLE", name.quoted()), &name, table).await?,
                            None => script::alias_type(&name, &rows),
                        }
                    }
                    Kind::Tables | Kind::Views => return Err(unsupported()),
                })
            }
            Place::Script { kind, name, .. } => {
                let (id, name) = self.object(job, conn, db_name, kind, &name).await?;
                match kind {
                    Kind::Tables => self.table(job, conn, db_name, &format!("CREATE TABLE {}", name.quoted()), &name, id).await,
                    _ => Ok(script::definition(&name, &self.query(job, conn, db, Query::Definition { id }).await?)),
                }
            }
            Place::Member { kind, name, part: Part::Triggers, member, .. } => {
                let trigger = member.strip_suffix(".sql").ok_or_else(unsupported)?;
                let (parent, _) = self.object(job, conn, db_name, kind, &name).await?;
                let rows = self.query(job, conn, db, Query::Trigger { parent, name: trigger.to_owned() }).await?;
                let (id, trigger) = catalog::found(&rows).ok_or_else(|| not_found(format!("There's no trigger {trigger} on {}", name.display())))?;
                Ok(script::definition(&trigger, &self.query(job, conn, db, Query::Definition { id }).await?))
            }
            _ => Err(unsupported()),
        }
    }

    /// A table's (or table type's) script, `header` first.
    async fn table(&self, job: &mut Job, conn: &str, db: &str, header: &str, name: &ObjName, id: i64) -> Result<String> {
        let mut parts = Vec::new();
        for part in [Part::Columns, Part::Keys, Part::Indexes, Part::Constraints] {
            parts.push(self.query(job, conn, Some(db), Query::Part { part, id }).await?);
        }
        Ok(script::table(header, name, &parts[0], &parts[1], &parts[2], &parts[3]))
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
