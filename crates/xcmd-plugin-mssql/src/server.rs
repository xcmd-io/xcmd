//! SQL Server itself: connecting, signing in, and running queries on a few
//! connections kept open per saved connection.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tiberius::{AuthMethod, Client, ColumnData, Config, EncryptionLevel, SqlBrowser};
use tokio::net::TcpStream;
use xcmd_plugin_kit::{Failure, Job, Result};
use xcmd_protocol::code;
use zeroize::Zeroizing;

use futures_util::StreamExt;

use crate::catalog::{Cell, Query, RowStream, Rows, Server};
use crate::connection::{self, Connection, Encryption, Route, SignIn};
use crate::link::{self, Link};
use crate::paths::quote;

type Sql = Client<Link>;

/// How long connecting may take.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Connections kept open per saved connection, for listings read side by
/// side.
const IDLE: usize = 4;

/// Login failed (wrong user or password).
const LOGIN_FAILED: u32 = 18456;

/// Finds a saved connection by name: its name as saved, and its settings.
pub type Lookup = Box<dyn Fn(&str) -> Result<(String, Connection)> + Send + Sync>;

pub struct SqlServer {
    idle: Mutex<HashMap<String, Vec<Sql>>>,
    /// Passwords that worked, while the plugin runs, so more connections
    /// open without asking again.
    passwords: Mutex<HashMap<String, Zeroizing<String>>>,
    lookup: Lookup,
}

impl SqlServer {
    /// Saved connections from `xcmd.toml`.
    pub fn new() -> Self {
        Self::with_lookup(Box::new(connection::find))
    }

    pub fn with_lookup(lookup: Lookup) -> Self {
        Self { idle: Mutex::default(), passwords: Mutex::default(), lookup }
    }

    /// Uses `password` for connection `conn` as if it had worked before
    /// (tests against a real server).
    #[cfg(test)]
    pub fn remember_password(&self, conn: &str, password: &str) {
        self.passwords.lock().unwrap().insert(conn.to_owned(), Zeroizing::new(password.to_owned()));
    }

    fn take(&self, conn: &str) -> Option<Sql> {
        self.idle.lock().unwrap().get_mut(conn).and_then(Vec::pop)
    }

    fn give_back(&self, conn: &str, client: Sql) {
        let mut idle = self.idle.lock().unwrap();
        let clients = idle.entry(conn.to_owned()).or_default();
        if clients.len() < IDLE {
            clients.push(client);
        }
    }

    /// Opens a connection to `name`, signing in: with the password that
    /// worked before, the saved one, or one asked for (again, while it
    /// fails). Asks once whether to trust an untrusted certificate.
    async fn connect(&self, job: &mut Job, name: &str) -> Result<Sql> {
        let (name, mut connection) = (self.lookup)(name)?;
        let sign_in = connection.sign_in();
        let secret = connection.secret();
        let mut problem: Option<String> = None;
        let mut routed: Option<(String, u16)> = None;
        loop {
            // The password, and whether to save it once it works.
            let (password, save) = match sign_in {
                SignIn::Integrated => (None, false),
                _ => {
                    // Asked again after a failure; otherwise the one that
                    // worked before, or the saved one.
                    let remembered = if problem.is_none() { self.passwords.lock().unwrap().get(&name).cloned() } else { None };
                    let known = match remembered {
                        Some(p) => Some(p),
                        None if problem.is_none() => secret.get().await.unwrap_or(None),
                        None => None,
                    };
                    match known {
                        Some(p) => (Some(p), false),
                        None => {
                            let (p, save) = connection::ask_password(&connection, problem.as_deref(), job).await?;
                            (Some(p), save)
                        }
                    }
                }
            };
            let auth = auth(&sign_in, password.as_deref().map(String::as_str))?;
            // A local server by its named pipe, then TCP (see `Address::routes`).
            let routes = match routed {
                Some(_) => vec![Route::Tcp],
                None => connection.address()?.routes(cfg!(windows), &computer_name()),
            };
            let mut pipe_failed: Option<String> = None;
            let mut opened = Err(Opening::Cancelled);
            for (i, route) in routes.iter().enumerate() {
                let config = config(&connection, auth.clone(), routed.as_ref(), route)?;
                opened = open(config, route, job).await;
                match (&opened, route) {
                    // Not there (pipes off, another instance's name): next.
                    // (Its certificate not trusted: there, so asked about.)
                    (Err(Opening::Failed(error @ tiberius::error::Error::Io { message, .. })), Route::Pipe(path))
                        if i + 1 < routes.len() && untrusted_certificate(error).is_none() =>
                    {
                        pipe_failed = Some(format!("{path}: {message}"));
                    }
                    _ => break,
                }
            }
            match opened {
                Ok(client) => {
                    if let Some(password) = password {
                        if save {
                            secret.set_or_confirm(&password, job).await?;
                        }
                        self.passwords.lock().unwrap().insert(name.clone(), password);
                    }
                    return Ok(client);
                }
                Err(Opening::Cancelled) => return Err(Failure::cancelled()),
                Err(Opening::Failed(tiberius::error::Error::Routing { host, port })) => routed = Some((host, port)),
                Err(Opening::Failed(tiberius::error::Error::Server(e))) if e.code() == LOGIN_FAILED && !matches!(sign_in, SignIn::Integrated) => {
                    self.passwords.lock().unwrap().remove(&name);
                    problem = Some(format!("Sign-in failed: {}", e.message()));
                }
                // rustls says so as a TLS error or (from inside the stream)
                // as an I/O one: "invalid peer certificate: UnknownIssuer".
                Err(Opening::Failed(ref error)) if !connection.trust_server_certificate && untrusted_certificate(error).is_some() => {
                    let message = untrusted_certificate(error).unwrap_or_default();
                    connection = connection::ask_trust(&name, &connection, &message, job).await?;
                }
                Err(Opening::Failed(error)) => return Err(connect_failure(&connection, error, pipe_failed.as_deref())),
            }
        }
    }
}

impl Default for SqlServer {
    fn default() -> Self {
        Self::new()
    }
}

impl Server for SqlServer {
    async fn query(&self, job: &mut Job, conn: &str, db: Option<&str>, query: &Query) -> Result<Rows> {
        let (sql, params) = query.sql();
        let sql = match db {
            Some(db) if query.in_database() => format!("USE {};\n{sql}", quote(db)),
            _ => sql,
        };
        // A kept connection may have been closed by the server meanwhile:
        // then once more, on a new one.
        for _ in 0..2 {
            let (mut client, kept) = match self.take(conn) {
                Some(client) => (client, true),
                None => (self.connect(job, conn).await?, false),
            };
            let result = tokio::select! {
                result = run(&mut client, &sql, &params) => result,
                // Dropping the connection stops the query.
                _ = job.cancelled() => return Err(Failure::cancelled()),
            };
            match result {
                Ok(rows) => {
                    self.give_back(conn, client);
                    return Ok(rows);
                }
                Err(tiberius::error::Error::Io { .. }) if kept => continue,
                Err(error @ tiberius::error::Error::Io { .. }) => return Err(failure(error)),
                Err(error) => {
                    self.give_back(conn, client);
                    return Err(failure(error));
                }
            }
        }
        Err(Failure::new("sql", "The connection to the server keeps closing"))
    }

    async fn stream(&self, job: &mut Job, conn: &str, db: &str, sql: String) -> Result<RowStream> {
        // Its own connection: it is busy while the rows are open.
        let mut client = self.connect(job, conn).await?;
        let sql = format!("USE {};\n{sql}", quote(db));
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            let stream = match client.simple_query(sql).await {
                Ok(stream) => stream,
                Err(error) => {
                    let _ = tx.send(Err(failure(error))).await;
                    return;
                }
            };
            let mut rows = stream.into_row_stream();
            while let Some(row) = rows.next().await {
                let item = row.map(|row| row.into_iter().map(cell).collect()).map_err(failure);
                // Closed: the rows aren't wanted any more. Dropping the
                // connection stops the query.
                if tx.send(item).await.is_err() {
                    return;
                }
            }
        });
        Ok(rx)
    }

    async fn forget(&self, conn: &str) {
        self.idle.lock().unwrap().remove(conn);
        self.passwords.lock().unwrap().remove(conn);
    }
}

async fn run(client: &mut Sql, sql: &str, params: &[String]) -> tiberius::Result<Rows> {
    let mut query = tiberius::Query::new(sql);
    for p in params {
        query.bind(p.clone());
    }
    let rows = query.query(client).await?.into_first_result().await?;
    Ok(rows.into_iter().map(|row| row.into_iter().map(cell).collect()).collect())
}

fn cell(data: ColumnData<'static>) -> Cell {
    let int = |v: Option<i64>| v.map_or(Cell::Null, Cell::Int);
    match data {
        ColumnData::I64(v) => int(v),
        ColumnData::I32(v) => int(v.map(i64::from)),
        ColumnData::I16(v) => int(v.map(i64::from)),
        ColumnData::U8(v) => int(v.map(i64::from)),
        ColumnData::Bit(v) => v.map_or(Cell::Null, Cell::Bool),
        ColumnData::F64(v) => v.map_or(Cell::Null, Cell::Float),
        ColumnData::F32(v) => v.map_or(Cell::Null, |f| Cell::Float(f64::from(f))),
        ColumnData::String(v) => v.map_or(Cell::Null, |s| Cell::Text(s.into_owned())),
        _ => Cell::Null,
    }
}

enum Opening {
    Cancelled,
    Failed(tiberius::error::Error),
}

/// The server's certificate wasn't trusted: why (from rustls, as a TLS or
/// an I/O error).
fn untrusted_certificate(error: &tiberius::error::Error) -> Option<String> {
    let message = match error {
        tiberius::error::Error::Tls(message) | tiberius::error::Error::Io { message, .. } => message,
        _ => return None,
    };
    let lower = message.to_lowercase();
    (lower.contains("certificate") && !lower.contains("client certificate")).then(|| message.clone())
}

/// This computer's name (local servers can be named by it).
fn computer_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

/// Opens a connection by `route`, a named pipe or TCP (finding a named
/// instance's port through SQL Browser), and signs in.
async fn open(config: Config, route: &Route, job: &mut Job) -> std::result::Result<Sql, Opening> {
    let connect = async {
        let link = match route {
            Route::Tcp => {
                let tcp = TcpStream::connect_named(&config).await?;
                tcp.set_nodelay(true)?;
                Link::tcp(tcp)
            }
            Route::Pipe(path) => link::pipe(path).await?,
        };
        Client::connect(config, link).await
    };
    tokio::select! {
        result = tokio::time::timeout(TIMEOUT, connect) => match result {
            Ok(result) => result.map_err(Opening::Failed),
            Err(_) => Err(Opening::Failed(tiberius::error::Error::Io {
                kind: std::io::ErrorKind::TimedOut,
                message: "The server didn't answer in 30 seconds".into(),
            })),
        },
        _ = job.cancelled() => Err(Opening::Cancelled),
    }
}

fn config(connection: &Connection, auth: AuthMethod, routed: Option<&(String, u16)>, route: &Route) -> Result<Config> {
    let address = connection.address()?;
    let mut config = Config::new();
    match routed {
        // By its pipe: the host names it for TLS, nothing else is needed.
        _ if matches!(route, Route::Pipe(_)) => config.host(&address.host),
        // Azure SQL sends clients on to another node.
        Some((host, port)) => {
            config.host(host);
            config.port(*port);
        }
        None => {
            config.host(&address.host);
            if let Some(port) = address.port {
                config.port(port);
            }
            if let Some(instance) = &address.instance {
                config.instance_name(instance);
            }
        }
    }
    config.application_name("Cross Commander");
    config.encryption(match connection.encryption {
        Encryption::Mandatory => EncryptionLevel::Required,
        Encryption::Strict => EncryptionLevel::Strict,
        Encryption::Optional => EncryptionLevel::On,
    });
    if connection.trust_server_certificate {
        config.trust_cert();
    }
    config.authentication(auth);
    Ok(config)
}

fn auth(sign_in: &SignIn, password: Option<&str>) -> Result<AuthMethod> {
    let password = password.unwrap_or_default();
    match sign_in {
        SignIn::Sql(user) => Ok(AuthMethod::sql_server(user, password)),
        SignIn::Windows(user) => windows(user, password),
        SignIn::Integrated => integrated(),
    }
}

#[cfg(windows)]
fn windows(user: &str, password: &str) -> Result<AuthMethod> {
    Ok(AuthMethod::windows(user, password))
}

#[cfg(not(windows))]
fn windows(_user: &str, _password: &str) -> Result<AuthMethod> {
    Err(Failure::new(
        code::UNSUPPORTED,
        "Signing in with a Windows account (DOMAIN\\name) works only on Windows. Here, use a SQL Server login, \
or leave the user empty to sign in as yourself with Kerberos (kinit first).",
    ))
}

#[cfg(any(windows, feature = "kerberos"))]
fn integrated() -> Result<AuthMethod> {
    Ok(AuthMethod::Integrated)
}


#[cfg(not(any(windows, feature = "kerberos")))]
fn integrated() -> Result<AuthMethod> {
    Err(Failure::new(
        code::UNSUPPORTED,
        "Signing in with Windows as yourself needs Kerberos, which this build of xcmd doesn't have. \
Use a SQL Server login instead.",
    ))
}

/// Why connecting failed, said so that it can be fixed (`pipe_failed`: its
/// named pipe was tried first, and why it failed).
fn connect_failure(connection: &Connection, error: tiberius::error::Error, pipe_failed: Option<&str>) -> Failure {
    match (&error, pipe_failed) {
        (tiberius::error::Error::Io { message, .. }, Some(pipe)) => Failure::new(
            "connect",
            format!(
                "Can't reach {}, neither by its named pipe ({pipe}) nor by TCP ({message}). Is SQL Server running? \
If it is, turn on Named Pipes or TCP/IP for it in SQL Server Configuration Manager.",
                connection.server
            ),
        ),
        (tiberius::error::Error::Io { kind: std::io::ErrorKind::ConnectionRefused, .. }, None) => Failure::new(
            "connect",
            format!(
                "{} refused the connection. Is SQL Server running there, and does it accept TCP/IP connections? \
(SQL Server Express doesn't by default: turn TCP/IP on in SQL Server Configuration Manager.)",
                connection.server
            ),
        ),
        (tiberius::error::Error::Io { message, .. }, None) => Failure::new("connect", format!("Can't reach {}: {message}", connection.server)),
        _ => failure(error),
    }
}

/// An error from SQL Server, as the user sees it.
fn failure(error: tiberius::error::Error) -> Failure {
    match error {
        tiberius::error::Error::Server(e) => {
            let code = match e.code() {
                // Can't open or use the database; permission denied.
                916 | 4060 | 229 | 230 | 262 | 297 | 300 => code::ACCESS_DENIED,
                _ => "sql",
            };
            Failure::new(code, format!("{} (SQL Server error {})", e.message(), e.code()))
        }
        error => Failure::new("sql", error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_untrusted_certificate_is_told_apart_from_other_failures() {
        let io = |message: &str| tiberius::error::Error::Io { kind: std::io::ErrorKind::InvalidData, message: message.into() };
        assert!(untrusted_certificate(&io("invalid peer certificate: UnknownIssuer")).is_some());
        assert!(untrusted_certificate(&tiberius::error::Error::Tls("invalid peer certificate: Expired".into())).is_some());
        assert!(untrusted_certificate(&io("connection refused")).is_none());
        assert!(untrusted_certificate(&io("the server asked for a client certificate")).is_none());
    }
}
