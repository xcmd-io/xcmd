//! SQL Server itself: connecting, signing in, and running queries on a few
//! connections kept open per saved connection.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tiberius::{AuthMethod, Client, ColumnData, Config, EncryptionLevel, SqlBrowser};
use tokio::net::TcpStream;
use xcmd_plugin_kit::ssh::{self, tunnel::tunnel};
use xcmd_plugin_kit::{Failure, Job, Result};
use xcmd_protocol::code;
use zeroize::Zeroizing;

use futures_util::StreamExt;

use crate::catalog::{Cell, ConsoleColumn, Event, Query, Ran, RowStream, Rows, Server, Session};
use crate::connection::{self, Connection, Encryption, Route, SignIn};
use crate::link::{self, Link};
use crate::paths::quote;

type Sql = Client<Link>;

/// The usual port.
const PORT: u16 = 1433;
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
    /// Saved connections from the settings file.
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
                        None if problem.is_none() => secret.get(job).await.unwrap_or(None),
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
            let through = match &connection.ssh {
                Some(name) => Some(tunnel(name, job).await?),
                None => None,
            };
            let routes = match routed {
                Some(_) => vec![Route::Tcp],
                None if through.is_some() => vec![Route::Tcp],
                None => connection.address()?.routes(cfg!(windows), &computer_name()),
            };
            let mut pipe_failed: Option<String> = None;
            let mut opened = Err(Opening::Cancelled);
            for (i, route) in routes.iter().enumerate() {
                let config = config(&connection, auth.clone(), routed.as_ref(), route)?;
                let forward = match &through {
                    None => None,
                    Some(client) => {
                        let (host, port) = match &routed {
                            Some((host, port)) => (host.clone(), *port),
                            None => connection.address().map(|a| (a.host, a.port.unwrap_or(PORT)))?,
                        };
                        Some((client.clone(), host, port))
                    }
                };
                opened = open(config, route, forward, job).await;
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
                Err(Opening::Tunnel(failure)) => return Err(failure),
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
    type Session = SqlSession;

    async fn session(&self, job: &mut Job, conn: &str) -> Result<SqlSession> {
        Ok(SqlSession { client: self.connect(job, conn).await? })
    }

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

/// The console's connection.
pub struct SqlSession {
    client: Sql,
}

impl Session for SqlSession {
    async fn run(&mut self, sql: &str, events: &tokio::sync::mpsc::Sender<Event>, stop: &mut tokio::sync::watch::Receiver<bool>) -> Result<Ran> {
        use tiberius::BatchItem;
        let client = &mut self.client;
        let batch = async {
            let mut items = client.batch(sql).await?;
            while let Some(item) = futures_util::TryStreamExt::try_next(&mut items).await? {
                let event = match item {
                    BatchItem::Metadata(meta) => Event::Columns(
                        meta.columns().iter().map(|c| ConsoleColumn { name: c.name().to_owned(), number: is_number(c.column_type()) }).collect(),
                    ),
                    BatchItem::Row(row) => Event::Row(row.into_iter().map(shown).collect()),
                    BatchItem::Message(m) => Event::Message(m.message),
                    BatchItem::Error(e) => Event::Error {
                        number: e.code(),
                        class: e.class(),
                        state: e.state(),
                        line: e.line(),
                        procedure: e.procedure().to_owned(),
                        message: e.message().to_owned(),
                    },
                    BatchItem::Count(n) => Event::Count(n),
                    BatchItem::Database(db) => Event::Database(db),
                    BatchItem::Transaction(open) => Event::Transaction(open),
                };
                // The console went away: the batch isn't wanted any more.
                if events.send(event).await.is_err() {
                    break;
                }
            }
            tiberius::Result::Ok(())
        };
        let finished = tokio::select! {
            result = batch => Some(result),
            _ = stop.wait_for(|&s| s) => None,
        };
        match finished {
            Some(result) => result.map(|()| Ran::Done).map_err(failure),
            // The batch's future is dropped: a TDS attention cancels it on
            // the server, which then answers what it was sending.
            None => {
                self.client.cancel_query().await.map_err(failure)?;
                Ok(Ran::Stopped)
            }
        }
    }
}

fn is_number(kind: tiberius::ColumnType) -> bool {
    use tiberius::ColumnType::*;
    matches!(kind, Int1 | Int2 | Int4 | Int8 | Intn | Float4 | Float8 | Floatn | Money | Money4 | Decimaln | Numericn)
}

/// Days from 0001-01-01 to 1970-01-01, and from 1900-01-01.
const DAYS_TO_1970: i64 = 719_162;
const DAYS_1900_TO_1970: i64 = 25_567;

/// The date `days` after 1970-01-01 (proleptic Gregorian), as
/// `YYYY-MM-DD` (Howard Hinnant's `civil_from_days`).
fn date(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// A time of day from `increments` of 10^-`scale` seconds, with `scale`
/// decimals.
fn time(increments: u64, scale: u8) -> String {
    let unit = 10u64.pow(u32::from(scale));
    let (secs, frac) = (increments / unit, increments % unit);
    let hms = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    if scale == 0 { hms } else { format!("{hms}.{frac:0width$}", width = usize::from(scale)) }
}

/// A value as the console shows it (None: NULL): as SQL Server Management
/// Studio does, more or less.
fn shown(data: ColumnData<'static>) -> Option<String> {
    use tiberius::time::{DateTime2, Time};
    let datetime2 = |dt: DateTime2| format!("{} {}", date(i64::from(dt.date().days()) - DAYS_TO_1970), time(dt.time().increments(), dt.time().scale()));
    Some(match data {
        ColumnData::U8(v) => v?.to_string(),
        ColumnData::I16(v) => v?.to_string(),
        ColumnData::I32(v) => v?.to_string(),
        ColumnData::I64(v) => v?.to_string(),
        ColumnData::F32(v) => v?.to_string(),
        ColumnData::F64(v) => v?.to_string(),
        ColumnData::Bit(v) => if v? { "1" } else { "0" }.to_owned(),
        ColumnData::String(v) => v?.into_owned(),
        ColumnData::Guid(v) => v?.to_string().to_uppercase(),
        ColumnData::Binary(v) => {
            let bytes = v?;
            // Enough for the widest a console cell gets.
            let mut hex: String = "0x".to_owned() + &bytes.iter().take(64).map(|b| format!("{b:02X}")).collect::<String>();
            if bytes.len() > 64 {
                hex.push('…');
            }
            hex
        }
        ColumnData::Numeric(v) => v?.to_string(),
        ColumnData::Xml(v) => v?.to_string(),
        ColumnData::DateTime(v) => {
            let v = v?;
            // 1/300 s.
            let ms = (u64::from(v.seconds_fragments()) * 10).div_ceil(3);
            let t = time(ms, 3);
            format!("{} {t}", date(i64::from(v.days()) - DAYS_1900_TO_1970))
        }
        ColumnData::SmallDateTime(v) => {
            let v = v?;
            format!("{} {}", date(i64::from(v.days()) - DAYS_1900_TO_1970), time(u64::from(v.seconds_fragments()) * 60, 0))
        }
        ColumnData::Date(v) => date(i64::from(v?.days()) - DAYS_TO_1970),
        ColumnData::Time(v) => {
            let v: Time = v?;
            time(v.increments(), v.scale())
        }
        ColumnData::DateTime2(v) => datetime2(v?),
        ColumnData::DateTimeOffset(v) => {
            let v = v?;
            // Kept in UTC: shown at its offset, as written.
            let dt = v.datetime2();
            let offset = i64::from(v.offset());
            let unit = 10u64.pow(u32::from(dt.time().scale()));
            let day = 86_400 * unit as i64;
            let at = i64::from(dt.date().days()) * day + dt.time().increments() as i64 + offset * 60 * unit as i64;
            let (days, inc) = (at.div_euclid(day), at.rem_euclid(day));
            let sign = if offset < 0 { '-' } else { '+' };
            format!(
                "{} {} {sign}{:02}:{:02}",
                date(days - DAYS_TO_1970),
                time(inc as u64, dt.time().scale()),
                offset.abs() / 60,
                offset.abs() % 60
            )
        }
    })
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
    /// The SSH server didn't go on to the server.
    Tunnel(Failure),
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
/// instance's port through SQL Browser), or through the SSH server of
/// `forward` to its host and port, and signs in.
async fn open(config: Config, route: &Route, forward: Option<(Arc<ssh::Client>, String, u16)>, job: &mut Job) -> std::result::Result<Sql, Opening> {
    // (Before the rest, to tell its failures apart.)
    let forwarded = match forward {
        None => None,
        Some((client, host, port)) => Some(tokio::select! {
            stream = client.open(&host, port) => Link::ssh(stream.map_err(Opening::Tunnel)?, client.clone()),
            _ = job.cancelled() => return Err(Opening::Cancelled),
        }),
    };
    let connect = async {
        let link = match route {
            _ if forwarded.is_some() => forwarded.expect("just checked"),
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
    // Queries take as long as they take: the user stops them.
    config.command_timeout(None);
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
                connection.place()
            ),
        ),
        (tiberius::error::Error::Io { kind: std::io::ErrorKind::ConnectionRefused, .. }, None) => Failure::new(
            "connect",
            format!(
                "{} refused the connection. Is SQL Server running there, and does it accept TCP/IP connections? \
(SQL Server Express doesn't by default: turn TCP/IP on in SQL Server Configuration Manager.)",
                connection.place()
            ),
        ),
        (tiberius::error::Error::Io { message, .. }, None) => Failure::new("connect", format!("Can't reach {}: {message}", connection.place())),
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
    fn values_are_shown_as_ssms_shows_them() {
        use tiberius::time::{Date, DateTime, DateTime2, DateTimeOffset, SmallDateTime, Time};
        let day = |y: i64| (y - 1) * 365 + (y - 1) / 4 - (y - 1) / 100 + (y - 1) / 400;
        // 2024-03-05: days since 0001-01-01.
        let d = (day(2024) + 31 + 29 + 4) as u32;
        assert_eq!(shown(ColumnData::Date(Some(Date::new(d)))).unwrap(), "2024-03-05");
        assert_eq!(shown(ColumnData::Time(Some(Time::new(372_301_234_567, 7)))).unwrap(), "10:20:30.1234567");
        assert_eq!(shown(ColumnData::DateTime2(Some(DateTime2::new(Date::new(d), Time::new(372_301, 1))))).unwrap(), "2024-03-05 10:20:30.1");
        // datetime: days since 1900-01-01, 1/300 s.
        let since_1900 = (u64::from(d) - day(1900) as u64) as i32;
        assert_eq!(shown(ColumnData::DateTime(Some(DateTime::new(since_1900, 300 * 37_230 + 150)))).unwrap(), "2024-03-05 10:20:30.500");
        assert_eq!(shown(ColumnData::SmallDateTime(Some(SmallDateTime::new(since_1900 as u16, 620)))).unwrap(), "2024-03-05 10:20:00");
        // Kept in UTC: 23:30 UTC at +02:00 is 01:30 the next day.
        let utc = DateTime2::new(Date::new(d), Time::new(23 * 3600 + 1800, 0));
        assert_eq!(shown(ColumnData::DateTimeOffset(Some(DateTimeOffset::new(utc, 120)))).unwrap(), "2024-03-06 01:30:00 +02:00");
        assert_eq!(shown(ColumnData::Binary(Some(vec![0xde, 0xad].into()))).unwrap(), "0xDEAD");
        assert_eq!(shown(ColumnData::Bit(Some(true))).unwrap(), "1");
        assert_eq!(shown(ColumnData::I32(None)), None);
        assert_eq!(date(-1), "1969-12-31");
    }

    #[test]
    fn an_untrusted_certificate_is_told_apart_from_other_failures() {
        let io = |message: &str| tiberius::error::Error::Io { kind: std::io::ErrorKind::InvalidData, message: message.into() };
        assert!(untrusted_certificate(&io("invalid peer certificate: UnknownIssuer")).is_some());
        assert!(untrusted_certificate(&tiberius::error::Error::Tls("invalid peer certificate: Expired".into())).is_some());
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
        use tokio::io::AsyncReadExt;
        use xcmd_plugin_kit::ssh::testing::TestServer;
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            // Takes the client's first byte (its prelogin's), and hangs up.
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (first, mut firsts) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let _ = first.send(socket.read_u8().await.unwrap_or(0));
                }
            });
            let bastion = TestServer::start(&[("db.internal", 1433, port), ("db.internal", 1500, port)]).await;
            let settings = bastion.settings();
            xcmd_core::config::update(|config| {
                *config = settings.parse().unwrap();
                Ok(())
            })
            .unwrap();
            let bastion_port = bastion.port.to_string();
            let entered = |name: &'static str, server: &'static str| {
                vec![("name", name), ("server", server), ("user", "sa"), ("ssh_host", "127.0.0.1"), ("ssh_port", bastion_port.as_str()), ("ssh_username", "tester")]
            };

            // A pipe isn't for there, and an instance needs its port.
            let (mut job, handle) = Job::detached(1);
            let servers = [("shop", r"np:.\SQLEXPRESS"), ("shop", r"db.internal\SALES"), ("shop", "db.internal"), ("sales", r"db.internal\SALES,1500"), ("local", "localhost")];
            for (q, (name, server)) in servers.into_iter().enumerate() {
                handle.answer(q as u64 + 1, "save", &entered(name, server));
            }
            handle.leave();
            for name in ["shop", "sales", "local"] {
                assert_eq!(connection::ask_new(&mut job).await.unwrap(), name);
            }
            assert_eq!(job.asked(), 5);
            let (_, shop) = connection::find("shop").unwrap();
            assert_eq!(shop.server, "db.internal");
            assert_eq!(shop.secret().account, format!("sa@db.internal via {}", bastion.name()));

            let server = SqlServer::new();
            for (n, name) in ["shop", "sales"].into_iter().enumerate() {
                server.remember_password(name, "x");
                let error = server.session(&mut job, name).await.err().unwrap();
                assert!(error.message.contains(" via "), "{}", error.message);
                assert_eq!(firsts.recv().await, Some(0x12), "a TDS prelogin");
                assert_eq!(bastion.forwarded.load(Ordering::Relaxed), n + 1);
            }
            // `localhost` is the SSH server, never this computer (nor its
            // named pipe).
            server.remember_password("local", "x");
            let error = server.session(&mut job, "local").await.err().unwrap();
            assert!(error.message.contains("can't connect to localhost:1433"), "{}", error.message);
            assert!(firsts.try_recv().is_err());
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

        let server = SqlServer::new();
        let plugin = std::sync::Arc::new(crate::plugin::Mssql { server });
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
        set(&["a"], &[("grid_isolation", text("read_committed"))]).unwrap();
        assert_eq!(get("a").grid_isolation, connection::GridIsolation::ReadCommitted);
        assert!(remembered("a"));
        set(&["a"], &[("encryption", text("strict"))]).unwrap();
        assert_eq!(get("a").encryption, Encryption::Strict);
        assert!(!remembered("a") && remembered("b"), "connects again with the new settings");
        assert!(saved(), "it is still the same account");
        // An instance needs its port through a tunnel.
        assert!(set(&["a"], &[("server", text(r"db\SALES")), ("ssh", text("me@bastion"))]).is_err());
        // No user: Windows sign-in.
        set(&["b"], &[("user", text(""))]).unwrap();
        assert_eq!(get("b").sign_in(), SignIn::Integrated);
        set(&["b"], &[("user", text("ann"))]).unwrap();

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
