//! MySQL and MariaDB themselves: connecting, signing in, and running
//! queries on a few connections kept open per saved connection.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mysql_async::consts::{ColumnType, StatusFlags};
use mysql_async::prelude::Queryable;
use mysql_async::{Column, Conn, DriverError, Error as MyError, Opts, OptsBuilder, Params, Row, SslOpts, Value};
use tokio::sync::{mpsc, watch};
use xcmd_plugin_kit::ssh::{self, tunnel::{self, tunnel}};
use xcmd_plugin_kit::{Failure, Job, Result};
use xcmd_protocol::code;
use zeroize::Zeroizing;

use crate::catalog::{Cell, ConsoleColumn, Event, Query, Ran, RowStream, Rows, Server, Session};
use crate::connection::{self, Address, Connection, Tls};

/// How long connecting may take.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Connections kept open per saved connection, for listings read side by
/// side.
const IDLE: usize = 4;
/// How long the server waits for the grid to read on (seconds), longer
/// than the grid keeps a query open while no one asks (its default of 60
/// would end the query under a grid left alone).
pub const NET_WRITE_TIMEOUT: u64 = 900;

/// Access denied (wrong user or password; for socket sign-in, the wrong
/// account on this computer).
const ACCESS_DENIED: [u16; 2] = [1045, 1698];

/// Finds a saved connection by name: its name as saved, and its settings.
pub type Lookup = Box<dyn Fn(&str) -> Result<(String, Connection)> + Send + Sync>;

pub struct MySql {
    idle: Mutex<HashMap<String, Vec<Conn>>>,
    /// Passwords that worked, while the plugin runs, so more connections
    /// open without asking again.
    passwords: Mutex<HashMap<String, Zeroizing<String>>>,
    /// Servers that didn't offer TLS (with `tls = "preferred"`).
    plain: Mutex<HashMap<String, bool>>,
    lookup: Lookup,
}

impl MySql {
    /// Saved connections from the settings file.
    pub fn new() -> Self {
        Self::with_lookup(Box::new(connection::find))
    }

    pub fn with_lookup(lookup: Lookup) -> Self {
        Self { idle: Mutex::default(), passwords: Mutex::default(), plain: Mutex::default(), lookup }
    }

    /// Uses `password` for connection `conn` as if it had worked before
    /// (tests against a real server).
    #[cfg(test)]
    pub fn remember_password(&self, conn: &str, password: &str) {
        self.passwords.lock().unwrap().insert(conn.to_owned(), Zeroizing::new(password.to_owned()));
    }

    fn take(&self, conn: &str) -> Option<Conn> {
        self.idle.lock().unwrap().get_mut(conn).and_then(Vec::pop)
    }

    fn give_back(&self, conn: &str, client: Conn) {
        let mut idle = self.idle.lock().unwrap();
        let clients = idle.entry(conn.to_owned()).or_default();
        if clients.len() < IDLE {
            clients.push(client);
        }
    }

    /// Opens a connection to `name`, signing in with the password that
    /// worked before, the saved one, or one asked for (again, while it
    /// fails). Asks once whether to trust an untrusted certificate. Also
    /// returns how it connected, for connecting again (to stop a query).
    async fn connect(&self, job: &mut Job, name: &str) -> Result<(Conn, Way)> {
        let (name, mut connection) = (self.lookup)(name)?;
        let secret = connection.secret();
        let mut problem: Option<String> = None;
        loop {
            // Asked again after a failure; otherwise the one that worked
            // before, or the saved one.
            let remembered = if problem.is_none() { self.passwords.lock().unwrap().get(&name).cloned() } else { None };
            let known = match remembered {
                Some(p) => Some(p),
                None if problem.is_none() => secret.get(job).await.unwrap_or(None),
                None => None,
            };
            let (password, save) = match known {
                Some(p) => (p, false),
                None => connection::ask_password(&connection, problem.as_deref(), job).await?,
            };
            let address = connection.address()?;
            let plain = self.plain.lock().unwrap().get(&name).copied().unwrap_or(false);
            let tls = match (connection.tls, &address) {
                (_, Address::Socket(_)) | (Tls::Disabled, _) => false,
                (Tls::Preferred, _) => !plain,
                (Tls::Required, _) => true,
            };
            let through = match (&connection.ssh, &address) {
                (Some(ssh), Address::Tcp { host, port }) => Some((tunnel(ssh, job).await?, host.clone(), *port)),
                _ => None,
            };
            let way = Way { opts: options(&connection, &address, &password, tls), through };
            match open(&way, job).await {
                Ok(conn) => {
                    if save {
                        secret.set_or_confirm(&password, job).await?;
                    }
                    self.passwords.lock().unwrap().insert(name.clone(), password);
                    return Ok((conn, way));
                }
                Err(Opening::Cancelled) => return Err(Failure::cancelled()),
                Err(Opening::Tunnel(failure)) => return Err(failure),
                Err(Opening::Failed(MyError::Driver(DriverError::NoClientSslFlagFromServer))) if connection.tls == Tls::Preferred => {
                    self.plain.lock().unwrap().insert(name.clone(), true);
                    // Tried again at once, without TLS (and without asking).
                    self.passwords.lock().unwrap().insert(name.clone(), password);
                }
                Err(Opening::Failed(MyError::Driver(DriverError::NoClientSslFlagFromServer))) => {
                    return Err(Failure::new(
                        "connect",
                        format!("{} doesn't offer TLS, and the connection requires it (tls = \"required\").", connection.place()),
                    ));
                }
                Err(Opening::Failed(MyError::Server(e))) if ACCESS_DENIED.contains(&e.code) => {
                    self.passwords.lock().unwrap().remove(&name);
                    problem = Some(format!("Sign-in failed: {}", e.message));
                }
                Err(Opening::Failed(ref error)) if !connection.trust_server_certificate && untrusted_certificate(error).is_some() => {
                    let message = untrusted_certificate(error).unwrap_or_default();
                    connection = connection::ask_trust(&name, &connection, &message, job).await?;
                    self.passwords.lock().unwrap().insert(name.clone(), password);
                }
                Err(Opening::Failed(error)) => return Err(connect_failure(&connection, error)),
            }
        }
    }
}

impl Default for MySql {
    fn default() -> Self {
        Self::new()
    }
}

/// How a connection was made, to make another.
#[derive(Clone)]
struct Way {
    opts: Opts,
    /// The SSH server to go through, and the server's host and port there.
    through: Option<(Arc<ssh::Client>, String, u16)>,
}

impl Way {
    async fn open(&self) -> std::result::Result<Conn, Opening> {
        let opts = match &self.through {
            None => self.opts.clone(),
            // The client only takes an address: a port here, for this
            // connection. (Its certificate is still checked for the real
            // host: see `options`.)
            Some((client, host, port)) => {
                let port = tunnel::local(client, host, *port).await.map_err(Opening::Tunnel)?;
                OptsBuilder::from_opts(self.opts.clone()).ip_or_hostname("127.0.0.1").tcp_port(port).into()
            }
        };
        Conn::new(opts).await.map_err(Opening::Failed)
    }
}

/// How to connect: with TLS (`tls`), the certificate checked unless the
/// connection trusts the server.
fn options(connection: &Connection, address: &Address, password: &str, tls: bool) -> Opts {
    let mut builder = OptsBuilder::default()
        .user(Some(connection.user.clone()))
        .pass(Some(password.to_owned()))
        .tcp_nodelay(true)
        .stmt_cache_size(16)
        .connect_attribute("program_name", "Cross Commander");
    builder = match address {
        // By default (not on Windows) the client asks the server for its
        // socket and moves to that path on this computer, even when the
        // server is another one.
        Address::Tcp { host, port } => builder.ip_or_hostname(host.clone()).tcp_port(*port).prefer_socket(false),
        Address::Socket(path) => builder.socket(Some(path.clone())).prefer_socket(true),
    };
    if tls {
        let trust = connection.trust_server_certificate;
        let mut ssl = SslOpts::default().with_danger_accept_invalid_certs(trust).with_danger_skip_domain_validation(trust);
        if let (Some(_), Address::Tcp { host, .. }) = (&connection.ssh, address) {
            ssl = ssl.with_danger_tls_hostname_override(Some(host.clone()));
        }
        builder = builder.ssl_opts(ssl);
    }
    builder.into()
}

enum Opening {
    Cancelled,
    /// The SSH server didn't go on to the server.
    Tunnel(Failure),
    Failed(MyError),
}

async fn open(way: &Way, job: &mut Job) -> std::result::Result<Conn, Opening> {
    tokio::select! {
        result = tokio::time::timeout(TIMEOUT, way.open()) => match result {
            Ok(result) => result,
            Err(_) => Err(Opening::Failed(MyError::Io(mysql_async::IoError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "The server didn't answer in 30 seconds",
            ))))),
        },
        _ = job.cancelled() => Err(Opening::Cancelled),
    }
}

/// The server's certificate wasn't trusted: why (from rustls).
fn untrusted_certificate(error: &MyError) -> Option<String> {
    let MyError::Io(io) = error else { return None };
    let message = io.to_string();
    let lower = message.to_lowercase();
    (lower.contains("certificate") && !lower.contains("client certificate")).then_some(message)
}

/// Why connecting failed, said so that it can be fixed.
fn connect_failure(connection: &Connection, error: MyError) -> Failure {
    match &error {
        MyError::Io(mysql_async::IoError::Io(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => Failure::new(
            "connect",
            format!(
                "{} refused the connection. Is MariaDB or MySQL running there, and does it listen on the network \
(bind-address, skip-networking)?",
                connection.place()
            ),
        ),
        MyError::Io(e) => Failure::new("connect", format!("Can't reach {}: {e}", connection.place())),
        _ => failure(error),
    }
}

/// An error from the server, as the user sees it.
pub fn failure(error: MyError) -> Failure {
    match error {
        MyError::Server(e) => {
            let code = match e.code {
                // Access denied: to a database, a table, a command.
                1044 | 1045 | 1142 | 1143 | 1227 | 1370 => code::ACCESS_DENIED,
                // Unknown database, table.
                1049 | 1146 => code::NOT_FOUND,
                _ => "sql",
            };
            Failure::new(code, format!("{} (error {})", e.message, e.code))
        }
        error => Failure::new("sql", error.to_string()),
    }
}

fn is_number(kind: ColumnType) -> bool {
    use ColumnType::*;
    matches!(kind, MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_LONG | MYSQL_TYPE_INT24 | MYSQL_TYPE_LONGLONG | MYSQL_TYPE_FLOAT | MYSQL_TYPE_DOUBLE | MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL)
}

fn is_integer(kind: ColumnType) -> bool {
    use ColumnType::*;
    matches!(kind, MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_LONG | MYSQL_TYPE_INT24 | MYSQL_TYPE_LONGLONG)
}

/// Bytes of a binary string (charset 63, `binary`), not text.
fn is_binary(column: &Column) -> bool {
    use ColumnType::*;
    column.character_set() == 63
        && matches!(
            column.column_type(),
            MYSQL_TYPE_STRING | MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR | MYSQL_TYPE_BLOB | MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_GEOMETRY
        )
}

/// A date or time value as MySQL writes it.
fn date_text(value: &Value) -> Option<String> {
    let frac = |us: u32| if us == 0 { String::new() } else { format!(".{us:06}") };
    match *value {
        Value::Date(y, m, d, 0, 0, 0, 0) => Some(format!("{y:04}-{m:02}-{d:02}")),
        Value::Date(y, m, d, h, mi, s, us) => Some(format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}{}", frac(us))),
        Value::Time(neg, days, h, mi, s, us) => {
            let hours = u64::from(days) * 24 + u64::from(h);
            Some(format!("{}{hours:02}:{mi:02}:{s:02}{}", if neg { "-" } else { "" }, frac(us)))
        }
        _ => None,
    }
}

/// A value read for the plugin itself.
fn cell(value: Value, column: &Column) -> Cell {
    match value {
        Value::NULL => Cell::Null,
        Value::Int(i) => Cell::Int(i),
        Value::UInt(u) => i64::try_from(u).map_or_else(|_| Cell::Text(u.to_string()), Cell::Int),
        Value::Float(f) => Cell::Float(f64::from(f)),
        Value::Double(f) => Cell::Float(f),
        Value::Bytes(bytes) => {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if is_integer(column.column_type()) {
                text.parse().map_or(Cell::Text(text), Cell::Int)
            } else {
                Cell::Text(text)
            }
        }
        other => date_text(&other).map_or(Cell::Null, Cell::Text),
    }
}

/// A value as the console shows it (None: NULL): binary strings in hex,
/// as `mysql --binary-as-hex` does.
fn shown(value: Value, column: &Column) -> Option<String> {
    Some(match value {
        Value::NULL => return None,
        Value::Bytes(bytes) if is_binary(column) => {
            // Enough for the widest a console cell gets.
            let mut hex: String = "0x".to_owned() + &bytes.iter().take(64).map(|b| format!("{b:02X}")).collect::<String>();
            if bytes.len() > 64 {
                hex.push('…');
            }
            hex
        }
        Value::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Value::Int(i) => i.to_string(),
        Value::UInt(u) => u.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Double(f) => f.to_string(),
        other => date_text(&other)?,
    })
}

fn rows(found: Vec<Row>) -> Rows {
    found
        .into_iter()
        .map(|row| {
            let columns = row.columns();
            row.unwrap().into_iter().zip(columns.iter()).map(|(v, c)| cell(v, c)).collect()
        })
        .collect()
}

/// Runs `sql`: as a prepared statement with its parameters, or as text
/// (`SHOW` can't be prepared everywhere).
async fn run(conn: &mut Conn, sql: &str, params: &[String]) -> mysql_async::Result<Rows> {
    let found: Vec<Row> = if params.is_empty() {
        conn.query(sql).await?
    } else {
        let params = Params::Positional(params.iter().map(|p| Value::from(p.as_str())).collect());
        conn.exec(sql, params).await?
    };
    Ok(rows(found))
}

impl Server for MySql {
    type Session = MySession;

    async fn session(&self, job: &mut Job, conn: &str) -> Result<MySession> {
        let (conn, way) = self.connect(job, conn).await?;
        Ok(MySession { conn, way })
    }

    async fn query(&self, job: &mut Job, conn: &str, query: &Query) -> Result<Rows> {
        let (sql, params) = query.sql();
        // A kept connection may have been closed by the server meanwhile
        // (wait_timeout): then once more, on a new one.
        for _ in 0..2 {
            let (mut client, kept) = match self.take(conn) {
                Some(client) => (client, true),
                None => (self.connect(job, conn).await?.0, false),
            };
            let result = tokio::select! {
                result = run(&mut client, &sql, &params) => result,
                // Dropping the connection reads what is left of the result,
                // which is small for these queries.
                _ = job.cancelled() => return Err(Failure::cancelled()),
            };
            match result {
                Ok(rows) => {
                    self.give_back(conn, client);
                    return Ok(rows);
                }
                Err(MyError::Io(_) | MyError::Driver(_)) if kept => continue,
                Err(error @ MyError::Server(_)) => {
                    self.give_back(conn, client);
                    return Err(failure(error));
                }
                Err(error) => return Err(failure(error)),
            }
        }
        Err(Failure::new("sql", "The connection to the server keeps closing"))
    }

    async fn stream(&self, job: &mut Job, conn: &str, sql: String) -> Result<RowStream> {
        // Its own connection: it is busy while the rows are open.
        let (mut client, _) = self.connect(job, conn).await?;
        client.query_drop(format!("SET SESSION net_write_timeout = {NET_WRITE_TIMEOUT}")).await.map_err(failure)?;
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            let read = async {
                let mut result = client.query_iter(sql).await?;
                while let Some(row) = result.next().await? {
                    let cells = row
                        .unwrap()
                        .into_iter()
                        .map(|v| match v {
                            Value::Bytes(b) => Cell::Text(String::from_utf8_lossy(&b).into_owned()),
                            _ => Cell::Null,
                        })
                        .collect();
                    // Closed: the rows aren't wanted any more.
                    if tx.send(Ok(cells)).await.is_err() {
                        break;
                    }
                }
                mysql_async::Result::Ok(())
            };
            if let Err(error) = read.await {
                let _ = tx.send(Err(failure(error))).await;
            }
            // Closing the connection stops the query; dropping it would
            // read the rest first.
            let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
        });
        Ok(rx)
    }

    async fn forget(&self, conn: &str) {
        self.idle.lock().unwrap().remove(conn);
        self.passwords.lock().unwrap().remove(conn);
        self.plain.lock().unwrap().remove(conn);
    }
}

/// The console's connection.
pub struct MySession {
    conn: Conn,
    /// To connect again, to kill a running statement.
    way: Way,
}

/// Stops what connection `id` runs, from a connection of its own.
async fn kill(way: Way, id: u32) {
    if let Ok(Ok(mut conn)) = tokio::time::timeout(Duration::from_secs(10), way.open()).await {
        let _ = conn.query_drop(format!("KILL QUERY {id}")).await;
        let _ = conn.disconnect().await;
    }
}

/// The first word of a statement, past comments.
fn first_word(sql: &str) -> String {
    let mut rest = sql.trim_start();
    loop {
        if let Some(r) = rest.strip_prefix("/*").filter(|r| !r.starts_with('!')) {
            rest = r.split_once("*/").map_or("", |(_, r)| r).trim_start();
        } else if rest.starts_with('#') || rest.starts_with("-- ") || rest.starts_with("--\t") || rest.starts_with("--\n") {
            rest = rest.split_once('\n').map_or("", |(_, r)| r).trim_start();
        } else {
            break;
        }
    }
    rest.chars().take_while(|c| c.is_ascii_alphabetic()).collect::<String>().to_ascii_uppercase()
}

/// Runs one statement, sending its result sets, rows and outcome.
async fn statement(conn: &mut Conn, sql: &str, events: &mpsc::Sender<Event>) -> mysql_async::Result<()> {
    let send = |event: Event| async move {
        // The console went away: nothing more to show.
        let _ = events.send(event).await;
    };
    let mut result = match conn.query_iter(sql).await {
        Ok(result) => result,
        Err(MyError::Server(e)) => {
            send(Event::Error { code: e.code, state: e.state, message: e.message }).await;
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    loop {
        let columns = result.columns().filter(|c| !c.is_empty());
        match columns {
            Some(columns) => {
                send(Event::Columns(columns.iter().map(|c| ConsoleColumn { name: c.name_str().into_owned(), number: is_number(c.column_type()) }).collect())).await;
                let mut n = 0u64;
                loop {
                    match result.next().await {
                        Ok(Some(row)) => {
                            n += 1;
                            let values = row.unwrap().into_iter().zip(columns.iter()).map(|(v, c)| shown(v, c)).collect();
                            send(Event::Row(values)).await;
                        }
                        Ok(None) => break,
                        Err(MyError::Server(e)) => {
                            send(Event::Set(n)).await;
                            send(Event::Error { code: e.code, state: e.state, message: e.message }).await;
                            return Ok(());
                        }
                        Err(e) => return Err(e),
                    }
                }
                send(Event::Set(n)).await;
            }
            None => {
                send(Event::Done { affected: result.affected_rows(), info: result.info().into_owned() }).await;
                if result.is_empty() {
                    break;
                }
                match result.next().await {
                    Ok(_) => {}
                    Err(MyError::Server(e)) => {
                        send(Event::Error { code: e.code, state: e.state, message: e.message }).await;
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                }
                // Nothing moved on: done (rather than around again).
                if result.columns().filter(|c| !c.is_empty()).is_none() && !result.is_empty() {
                    break;
                }
                continue;
            }
        }
        if result.is_empty() {
            break;
        }
    }
    Ok(())
}

/// What follows a statement: its warnings, whether a transaction is open,
/// and (after `USE`, `DROP`) the database.
async fn afterwards(conn: &mut Conn, sql: &str, events: &mpsc::Sender<Event>) -> mysql_async::Result<()> {
    if conn.get_warnings() > 0 {
        let warnings: Vec<Row> = conn.query("SHOW WARNINGS").await?;
        for row in warnings {
            let values = row.unwrap();
            let text = |i: usize| match values.get(i) {
                Some(Value::Bytes(b)) => String::from_utf8_lossy(b).into_owned(),
                Some(Value::Int(n)) => n.to_string(),
                Some(Value::UInt(n)) => n.to_string(),
                _ => String::new(),
            };
            let _ = events.send(Event::Warning { level: text(0), code: text(1).parse().unwrap_or(0), message: text(2) }).await;
        }
    }
    let open = conn.last_ok_packet().is_some_and(|ok| ok.status_flags().contains(StatusFlags::SERVER_STATUS_IN_TRANS));
    let _ = events.send(Event::Transaction(open)).await;
    if matches!(first_word(sql).as_str(), "USE" | "DROP") {
        let db: Vec<Option<String>> = conn.query("SELECT DATABASE()").await?;
        let _ = events.send(Event::Database(db.into_iter().next().flatten().unwrap_or_default())).await;
    }
    Ok(())
}

impl Session for MySession {
    async fn run(&mut self, sql: &str, events: &mpsc::Sender<Event>, stop: &mut watch::Receiver<bool>) -> Result<Ran> {
        let id = self.conn.id();
        let way = self.way.clone();
        let ran = {
            let work = statement(&mut self.conn, sql, events);
            tokio::pin!(work);
            tokio::select! {
                result = &mut work => result.map(|()| Ran::Done),
                _ = async { stop.wait_for(|&s| s).await.is_ok() } => {
                    // Killed, it ends at once with an error ("Query
                    // execution was interrupted").
                    kill(way, id).await;
                    (&mut work).await.map(|()| Ran::Stopped)
                }
            }
        };
        let ran = ran.map_err(failure)?;
        match afterwards(&mut self.conn, sql, events).await {
            Ok(()) | Err(MyError::Server(_)) => Ok(ran),
            Err(e) => Err(failure(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_times_are_written_as_mysql_does() {
        assert_eq!(date_text(&Value::Date(2024, 3, 5, 0, 0, 0, 0)).unwrap(), "2024-03-05");
        assert_eq!(date_text(&Value::Date(2024, 3, 5, 10, 20, 30, 0)).unwrap(), "2024-03-05 10:20:30");
        assert_eq!(date_text(&Value::Date(2024, 3, 5, 10, 20, 30, 1500)).unwrap(), "2024-03-05 10:20:30.001500");
        assert_eq!(date_text(&Value::Time(true, 1, 2, 3, 4, 0)).unwrap(), "-26:03:04");
    }

    #[test]
    fn the_first_word_is_found_past_comments() {
        assert_eq!(first_word("  /* x */ -- y\n# z\nuse shop"), "USE");
        assert_eq!(first_word("DROP DATABASE x"), "DROP");
        assert_eq!(first_word("/*!40101 SET x=1 */"), "");
    }

    /// Otherwise the client would leave the server for one on this computer
    /// whose socket has the same path and that takes the same sign-in.
    #[test]
    fn a_server_reached_by_tcp_is_not_swapped_for_a_local_socket() {
        let opts = |server: &str| {
            let connection = Connection::new(server, "root", "");
            options(&connection, &connection.address().unwrap(), "", false)
        };
        for server in ["db.example.com", "localhost", "127.0.0.1:3307"] {
            assert!(!opts(server).prefer_socket(), "{server}");
            assert_eq!(opts(server).socket(), None, "{server}");
        }
        assert_eq!(opts("/run/mysqld/mysqld.sock").socket(), Some("/run/mysqld/mysqld.sock"));
    }

    #[test]
    fn an_untrusted_certificate_is_told_apart_from_other_failures() {
        let io = |m: &str| MyError::Io(mysql_async::IoError::Io(std::io::Error::other(m.to_owned())));
        assert!(untrusted_certificate(&io("invalid peer certificate: UnknownIssuer")).is_some());
        assert!(untrusted_certificate(&io("connection refused")).is_none());
        assert!(untrusted_certificate(&io("the server asked for a client certificate")).is_none());
    }

    /// In a process of its own, with its own settings and saved passwords.
    #[test]
    fn a_server_behind_an_ssh_server() {
        const CHILD: &str = "XCMD_TEST_TUNNEL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let data = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "server::tests::a_server_behind_an_ssh_server", "--nocapture"])
                .env(CHILD, "1")
                .env(xcmd_core::config::CONFIG_DIR_VAR, data.path())
                .env(xcmd_core::secrets::SECRETS_VAR, "file")
                .output()
                .unwrap();
            assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        }
        use std::sync::atomic::Ordering;
        use tokio::io::AsyncWriteExt;
        use xcmd_plugin_kit::ssh::testing::TestServer;
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            // A MySQL server that is full: it says so instead of a greeting.
            let full = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = full.local_addr().unwrap().port();
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = full.accept().await {
                    let mut packet = vec![0xff];
                    packet.extend(1040u16.to_le_bytes());
                    packet.extend(b"Too many connections");
                    let mut bytes = vec![packet.len() as u8, 0, 0, 0];
                    bytes.extend(packet);
                    socket.write_all(&bytes).await.unwrap();
                }
            });
            let bastion = TestServer::start(&[("db.internal", 3306, port)]).await;
            let settings = bastion.settings();
            xcmd_core::config::update(|config| {
                *config = settings.parse().unwrap();
                Ok(())
            })
            .unwrap();
            let bastion_port = bastion.port.to_string();
            let entered = |name: &'static str, server: &'static str| {
                vec![("name", name), ("server", server), ("user", "app"), ("ssh_host", "127.0.0.1"), ("ssh_port", bastion_port.as_str()), ("ssh_username", "tester")]
            };

            // Entered in the form (a socket isn't for there), and saved.
            let (mut job, handle) = Job::detached(1);
            handle.answer(1, "save", &entered("shop", "/run/mysqld/mysqld.sock"));
            handle.answer(2, "save", &entered("shop", "db.internal"));
            handle.answer(3, "save", &entered("lost", "nowhere.internal:3307"));
            handle.leave();
            assert_eq!(connection::ask_new(&mut job).await.unwrap(), "shop");
            assert_eq!(connection::ask_new(&mut job).await.unwrap(), "lost");
            assert_eq!(job.asked(), 3);
            let (_, shop) = connection::find("shop").unwrap();
            assert_eq!(shop.ssh, Some(bastion.name()));
            assert_eq!(shop.secret().account, format!("app@db.internal via {}", bastion.name()));
            assert_eq!(shop.place(), format!("db.internal via {}", bastion.name()));

            // The server there answers, by the name only the SSH server knows.
            let mysql = MySql::new();
            mysql.remember_password("shop", "x");
            mysql.remember_password("lost", "x");
            let error = mysql.session(&mut job, "shop").await.err().unwrap();
            assert!(error.message.contains("Too many connections"), "{}", error.message);
            assert_eq!(bastion.forwarded.load(Ordering::Relaxed), 1);
            let error = mysql.session(&mut job, "lost").await.err().unwrap();
            assert!(error.message.contains("can't connect to nowhere.internal:3307"), "{}", error.message);

            // Another connection the same way (to stop a query) goes through
            // too; its certificate is checked for the real name.
            let way = Way {
                opts: options(&shop, &shop.address().unwrap(), "x", true),
                through: Some((tunnel(&bastion.name(), &mut job).await.unwrap(), "db.internal".into(), 3306)),
            };
            for n in 2..4 {
                assert!(matches!(way.open().await, Err(Opening::Failed(MyError::Server(e))) if e.code == 1040));
                assert_eq!(bastion.forwarded.load(Ordering::Relaxed), n);
            }
            assert_eq!(way.opts.ssl_opts().unwrap().tls_hostname_override(), Some("db.internal"));
            assert!(!way.opts.prefer_socket());

            // The SSH server is forgotten with the last connection to it.
            let hops = || xcmd_core::config::load().unwrap()["ssh"].as_table().unwrap().len();
            let plugin = std::sync::Arc::new(crate::plugin::MySqlPlugin { server: mysql });
            for (name, left) in [("shop", 1), ("lost", 0)] {
                let (job, _handle) = Job::detached(9);
                let request = xcmd_protocol::Request::Delete { id: 9, path: String::new(), names: vec![name.into()], trash: false };
                xcmd_plugin_kit::Plugin::handle(plugin.clone(), request, job).await.unwrap();
                assert_eq!(hops(), left);
            }
        });
    }

    /// Properties of saved connections. (In a process of its own, with its
    /// own settings and saved passwords.)
    #[test]
    fn saved_connections_are_changed_in_properties() {
        use xcmd_protocol::props::{PropChange, PropItem, PropValue};
        use xcmd_protocol::{Request, Response};
        const CHILD: &str = "XCMD_TEST_PROPERTIES_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let data = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "server::tests::saved_connections_are_changed_in_properties", "--nocapture"])
                .env(CHILD, "1")
                .env(xcmd_core::config::CONFIG_DIR_VAR, data.path())
                .env(xcmd_core::secrets::SECRETS_VAR, "file")
                .output()
                .unwrap();
            assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        }
        let key = xcmd_core::secrets::create(&xcmd_core::secrets::store_dir().unwrap(), "master").unwrap();
        let sink = xcmd_plugin_kit::capture();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let account = Connection { trust_server_certificate: true, ..Connection::new("db.example.com", "ann", "") };
        connection::STORE.insert("a", &account).unwrap();
        connection::STORE.insert("b", &account).unwrap();
        let (mut job, handle) = Job::detached(1);
        handle.unlock_answer(1, Some(&key));
        runtime.block_on(account.secret().set("pw", &mut job)).unwrap();
        // (Told apart without reading it, which would need the key.)
        let saved = || {
            let (package, name) = xcmd_core::secrets::entry_name(&account.secret().service, &account.secret().account);
            xcmd_core::secrets::has(&xcmd_core::secrets::store_dir().unwrap(), &package, &name)
        };
        assert!(saved());

        let server = MySql::new();
        let plugin = std::sync::Arc::new(crate::plugin::MySqlPlugin { server });
        let remembered = |name: &str| plugin.server.passwords.lock().unwrap().contains_key(name);
        let remember = || ["a", "b"].into_iter().for_each(|name| plugin.server.remember_password(name, "pw"));
        let run = |request: Request| {
            sink.lock().unwrap().clear();
            let (job, _handle) = Job::detached(request.id());
            let result = runtime.block_on(xcmd_plugin_kit::Plugin::handle(plugin.clone(), request, job));
            let items: Vec<PropItem> = sink.lock().unwrap().iter().filter_map(|r| if let Response::Props { items, .. } = r { Some(items.clone()) } else { None }).flatten().collect();
            result.map(|()| items)
        };
        let set = |names: &[&str], set: &[(&str, PropValue)]| {
            let set = set.iter().map(|(k, v)| ((*k).to_owned(), PropChange::Set(v.clone()))).collect();
            run(Request::SetProps { id: 3, path: String::new(), names: names.iter().map(|n| (*n).to_owned()).collect(), set, recurse: false })
        };
        let text = |t: &str| PropValue::Text(t.into());
        let get = |name: &str| connection::find(name).unwrap().1;

        // Every setting declared has a value, and nothing else does.
        let shown = run(Request::Props { id: 2, path: String::new(), names: vec!["a".into(), "gone".into()] }).unwrap();
        assert_eq!(shown.len(), 1);
        let declared: Vec<String> = connection::declared().into_iter().map(|d| d.key).collect();
        for key in &declared {
            assert!(shown[0].get(key).is_some(), "{key}");
        }
        assert_eq!(shown[0].values.len(), declared.len());
        assert_eq!(shown[0].get("trust_server_certificate"), Some(&PropValue::Bool(true)));
        assert!(run(Request::Props { id: 2, path: "/a".into(), names: vec!["db".into()] }).unwrap().is_empty(), "a database has none");

        // What only the plugin looks at closes nothing.
        remember();
        set(&["a", "b"], &[("read_only", PropValue::Bool(false)), ("database", text(" shop "))]).unwrap();
        assert_eq!((get("a").read_only, get("b").database.as_str()), (false, "shop"));
        assert!(remembered("a") && remembered("b"));
        remember();
        set(&["a"], &[("tls", text("required"))]).unwrap();
        assert_eq!(get("a").tls, Tls::Required);
        assert!(!remembered("a") && remembered("b"), "connects again with the new settings");
        assert!(saved(), "it is still the same account");
        assert_eq!(set(&["a"], &[("tls", text("sometimes"))]).unwrap_err().code, code::INVALID_VALUE);
        // A socket isn't reached through a tunnel.
        assert!(set(&["a"], &[("server", text("/run/mysqld/mysqld.sock")), ("ssh", text("me@bastion"))]).is_err());

        // Refused as a whole, with nothing saved.
        let before = get("a");
        for (key, value) in [("server", text("")), ("read_only", text("maybe")), ("ssh", text("bastion")), ("password", text("x"))] {
            let error = set(&["b", "a"], &[("database", text("other")), (key, value)]).unwrap_err();
            assert_eq!(error.code, code::INVALID_VALUE, "{key}: {}", error.message);
            assert_eq!((get("a"), get("b").database.as_str()), (before.clone(), "shop"));
        }
        assert_eq!(set(&["a", "gone"], &[("database", text("other"))]).unwrap_err().code, code::NOT_FOUND);
        assert_eq!(get("a"), before);

        // Another way there is another server: its certificate isn't trusted
        // yet. The password stays for the other connection.
        set(&["a"], &[("ssh", text("me@Bastion"))]).unwrap();
        assert_eq!((get("a").ssh.as_deref(), get("a").trust_server_certificate), (Some("me@bastion"), false));
        assert!(xcmd_core::config::load().unwrap()["ssh"].get("me@bastion").is_some());
        assert!(saved());
        // Unless that is said too; and now no connection has the account.
        set(&["b"], &[("server", text("other.example.com")), ("trust_server_certificate", PropValue::Bool(true))]).unwrap();
        assert!(get("b").trust_server_certificate);
        assert!(!saved());
        // The same server written another way is no other one.
        set(&["b"], &[("server", text("OTHER.example.com"))]).unwrap();
        assert!(get("b").trust_server_certificate);
    }
}
