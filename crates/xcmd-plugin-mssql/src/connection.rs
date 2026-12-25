//! Saved connections: `[plugin.mssql.connections.<name>]` in the settings file.
//! Passwords are kept in the OS credential store, never in the file.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use xcmd_plugin_kit::connections::{validate_name, Store};
use xcmd_plugin_kit::credentials::Secret;
use xcmd_plugin_kit::settings::{self, Settings, CONNECTION};
use xcmd_plugin_kit::ssh::{self, tunnel};
use xcmd_plugin_kit::{field, Failure, Job, Result};
use xcmd_protocol::props::{PropChange, PropDecl, PropType, PropValue};
use xcmd_protocol::{code, Choice, FormField, Kind};

pub const STORE: Store = Store { id: "mssql", label: "SQL Server" };

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    /// `host`, `host\instance`, `host,port` (or both), as in SSMS.
    pub server: String,
    /// Who signs in: empty, Windows sign-in as the current user;
    /// `DOMAIN\name`, Windows sign-in with that account and a password;
    /// anything else, a SQL login and its password.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user: String,
    /// The database to open first (empty: the list of databases).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub database: String,
    #[serde(default, skip_serializing_if = "Encryption::is_default")]
    pub encryption: Encryption,
    /// Accept the server's certificate without checking who issued it
    /// (asked the first time a server's certificate isn't trusted).
    #[serde(default, skip_serializing_if = "is_false")]
    pub trust_server_certificate: bool,
    /// Browsing only: nothing in the server is changed through the panels
    /// (the console still runs anything). New connections are read-only.
    #[serde(default = "yes")]
    pub read_only: bool,
    /// The SSH server to go through (`user@host`, `user@host:port`), which
    /// `[ssh]` has more about. The server is then as that one knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<String>,
    /// How tables' rows are read for viewing (see [`GridIsolation`]).
    #[serde(default, skip_serializing_if = "GridIsolation::is_default")]
    pub grid_isolation: GridIsolation,
}

/// How tables' rows are read for viewing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GridIsolation {
    /// Without shared locks, which would hold up writers while a grid
    /// waits: read-committed snapshot if the database has it on, else
    /// snapshot isolation if it allows it, else READ UNCOMMITTED (a dirty
    /// read).
    #[default]
    Auto,
    /// READ COMMITTED with locks; a grid left alone closes its query
    /// sooner.
    ReadCommitted,
}

impl GridIsolation {
    fn is_default(&self) -> bool {
        *self == GridIsolation::Auto
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn yes() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Encryption {
    /// Encrypt everything, and fail if the server can't.
    #[default]
    Mandatory,
    /// TDS 8: TLS before anything else (SQL Server 2022, Azure SQL).
    Strict,
    /// Encrypt if the server can.
    Optional,
}

impl Encryption {
    fn is_default(&self) -> bool {
        *self == Encryption::Mandatory
    }
}

/// How a connection signs in (see [`Connection::user`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignIn {
    /// Windows sign-in as the current user (SSPI; Kerberos elsewhere).
    Integrated,
    /// Windows sign-in with this `DOMAIN\name` and a password.
    Windows(String),
    /// A SQL Server login and its password.
    Sql(String),
}

/// Where a server is: host, instance and port, from `server`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    pub host: String,
    pub instance: Option<String>,
    pub port: Option<u16>,
    /// How to reach it, as the server says (`tcp:`, `np:`) or else any.
    pub transport: Transport,
}

/// How a server is reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    /// This computer's servers by their local named pipe first (on
    /// Windows; it works where TCP/IP is off, as for a new SQL Server
    /// Express), then TCP; others by TCP.
    Any,
    /// `tcp:`: TCP only.
    Tcp,
    /// `np:`: this named pipe only (Windows).
    Pipe(String),
}

/// A way to try, in order (see [`Address::routes`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Pipe(String),
    Tcp,
}

/// The pipe of instance `instance` (None: the default one) on `host`
/// (`.`: this computer): `\\.\pipe\sql\query`, `\\.\pipe\MSSQL$NAME\sql\query`.
pub fn pipe_path(host: &str, instance: Option<&str>) -> String {
    match instance {
        None => format!(r"\\{host}\pipe\sql\query"),
        Some(instance) => format!(r"\\{host}\pipe\MSSQL${instance}\sql\query"),
    }
}

impl Address {
    /// Whether it names this computer (`computer`: its name).
    pub fn is_local(&self, computer: &str) -> bool {
        let h = self.host.as_str();
        h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1" || (!computer.is_empty() && h.eq_ignore_ascii_case(computer))
    }

    /// The ways to try, in order: on Windows (`windows`) a local server's
    /// named pipe, then TCP; `np:` its pipe; `tcp:` and other servers TCP.
    pub fn routes(&self, windows: bool, computer: &str) -> Vec<Route> {
        match &self.transport {
            Transport::Tcp => vec![Route::Tcp],
            Transport::Pipe(path) => vec![Route::Pipe(path.clone())],
            Transport::Any if windows && self.port.is_none() && self.is_local(computer) => {
                vec![Route::Pipe(pipe_path(".", self.instance.as_deref())), Route::Tcp]
            }
            Transport::Any => vec![Route::Tcp],
        }
    }
}

impl Connection {
    pub fn new(server: &str, user: &str, database: &str) -> Self {
        Self {
            server: server.trim().to_owned(),
            user: user.trim().to_owned(),
            database: database.trim().to_owned(),
            encryption: Encryption::default(),
            trust_server_certificate: false,
            read_only: true,
            ssh: None,
            grid_isolation: GridIsolation::Auto,
        }
    }

    pub fn sign_in(&self) -> SignIn {
        match self.user.as_str() {
            "" => SignIn::Integrated,
            user if user.contains('\\') => SignIn::Windows(user.to_owned()),
            user => SignIn::Sql(user.to_owned()),
        }
    }

    pub fn address(&self) -> Result<Address> {
        let invalid = || {
            Failure::new(code::INVALID_VALUE, "Enter the server as host, host\\instance or host,port (for example db.example.com,1433)")
        };
        let text = self.server.trim();
        // `np:` and `tcp:`, as SSMS and connection strings write them.
        let lower = text.to_ascii_lowercase();
        if lower.starts_with("np:") {
            return named_pipe(&text[3..]);
        }
        let (text, transport) = if lower.starts_with("tcp:") { (&text[4..], Transport::Tcp) } else { (text, Transport::Any) };
        let (rest, port) = match text.rsplit_once(',') {
            Some((rest, port)) => (rest, Some(port.trim().parse::<u16>().ok().filter(|&p| p > 0).ok_or_else(invalid)?)),
            None => (text, None),
        };
        let (host, instance) = match rest.split_once('\\') {
            Some((host, instance)) => (host.trim(), Some(instance.trim())),
            None => (rest.trim(), None),
        };
        // `.` and `(local)` as SSMS takes them.
        let host = if host == "." || host.eq_ignore_ascii_case("(local)") { "localhost" } else { host };
        if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) || instance.is_some_and(str::is_empty) {
            return Err(invalid());
        }
        Ok(Address { host: host.to_owned(), instance: instance.map(str::to_owned), port, transport })
    }

    pub fn validate(&self) -> Result<()> {
        let address = self.address()?;
        if let Some(ssh) = &self.ssh {
            tunnel::Hop::parse(ssh)?;
            if matches!(address.transport, Transport::Pipe(_)) {
                return Err(Failure::new(code::INVALID_VALUE, "A named pipe can't be reached through an SSH tunnel: enter the server as host or host,port"));
            }
            // (SQL Browser, which knows the port, answers by UDP.)
            if address.instance.is_some() && address.port.is_none() {
                return Err(Failure::new(code::INVALID_VALUE, "Through an SSH tunnel, a named instance needs its port: host\\instance,port"));
            }
        }
        if self.user.chars().any(char::is_control) || self.database.chars().any(char::is_control) {
            return Err(Failure::new(code::INVALID_VALUE, "The user and the database can't contain control characters"));
        }
        Ok(())
    }

    /// Its saved password's place in the credential store: one per
    /// account on a server, shared by connections to it.
    pub fn secret(&self) -> Secret {
        Secret::new("xcmd.mssql", ssh::via(format!("{}@{}", self.user, self.server.trim().to_lowercase()), self.ssh.as_deref()))
    }

    /// The server, and how it is reached if not straight.
    pub fn place(&self) -> String {
        ssh::via(self.server.clone(), self.ssh.as_deref())
    }

    /// The Sign-in column.
    pub fn sign_in_label(&self) -> String {
        match self.sign_in() {
            SignIn::Integrated => "Windows (you)".into(),
            SignIn::Windows(user) => format!("Windows ({user})"),
            SignIn::Sql(user) => user,
        }
    }
}

/// What follows `np:`: a pipe's path (`\\server\pipe\…`), or a server as
/// usual (`.\SQLEXPRESS`), whose instance's usual pipe it means.
fn named_pipe(text: &str) -> Result<Address> {
    let invalid = || Failure::new(code::INVALID_VALUE, "After np: enter a pipe (\\\\server\\pipe\\sql\\query) or a server (.\\SQLEXPRESS)");
    let text = text.trim();
    if let Some(rest) = text.strip_prefix(r"\\") {
        let host = rest.split('\\').next().unwrap_or_default();
        if host.is_empty() || !rest[host.len()..].to_ascii_lowercase().starts_with(r"\pipe\") {
            return Err(invalid());
        }
        let host = if host == "." { "localhost" } else { host };
        return Ok(Address { host: host.to_owned(), instance: None, port: None, transport: Transport::Pipe(text.to_owned()) });
    }
    if text.contains(',') {
        return Err(invalid());
    }
    let (host, instance) = match text.split_once('\\') {
        Some((host, instance)) => (host.trim(), Some(instance.trim()).filter(|i| !i.is_empty())),
        None => (text, None),
    };
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid());
    }
    let local = host == "." || host.eq_ignore_ascii_case("(local)") || host.eq_ignore_ascii_case("localhost");
    let path = pipe_path(if local { "." } else { host }, instance);
    let host = if local { "localhost" } else { host };
    Ok(Address { host: host.to_owned(), instance: instance.map(str::to_owned), port: None, transport: Transport::Pipe(path) })
}

/// How `encryption` is shown and set.
const ENCRYPTION: [(&str, Encryption); 3] = [("mandatory", Encryption::Mandatory), ("strict", Encryption::Strict), ("optional", Encryption::Optional)];

/// How `grid_isolation` is shown and set.
const GRID_ISOLATION: [(&str, GridIsolation); 2] = [("auto", GridIsolation::Auto), ("read_committed", GridIsolation::ReadCommitted)];

/// The settings Properties shows, of the saved connections only.
pub fn declared() -> Vec<PropDecl> {
    vec![
        PropDecl::new("server", "Server", PropType::Text, CONNECTION).edit().only(Kind::Dir).hint("host, host\\instance or host,port"),
        PropDecl::new("user", "User", PropType::Text, CONNECTION)
            .edit()
            .only(Kind::Dir)
            .hint("empty: Windows sign-in as yourself; DOMAIN\\name: another Windows account; else a SQL Server login"),
        PropDecl::new("database", "Database", PropType::Text, CONNECTION).edit().only(Kind::Dir).hint("opened first; empty: the list of databases"),
        PropDecl::new("encryption", "Encryption", PropType::Choice, CONNECTION).edit().only(Kind::Dir).choices(&[
            ("mandatory", "Always"),
            ("strict", "Always, from the start (TDS 8)"),
            ("optional", "If the server can"),
        ]),
        PropDecl::new("trust_server_certificate", "Trust the server's certificate", PropType::Flag, CONNECTION)
            .edit()
            .only(Kind::Dir)
            .hint("without checking who issued it; asked again for another server or tunnel"),
        PropDecl::new("ssh", "SSH tunnel", PropType::Text, CONNECTION)
            .edit()
            .only(Kind::Dir)
            .hint("the SSH server to go through: user@host or user@host:port; empty: none"),
        PropDecl::new("read_only", "Read only", PropType::Flag, CONNECTION)
            .edit()
            .only(Kind::Dir)
            .hint("for the panels, which can't change anything in the server yet; the console runs anything"),
        PropDecl::new("grid_isolation", "Reading rows", PropType::Choice, CONNECTION)
            .edit()
            .only(Kind::Dir)
            .choices(&[("auto", "Never hold up writers"), ("read_committed", "Only committed rows (locks)")])
            .hint("in the grid; without snapshots on, not holding up writers means dirty reads"),
    ]
}

impl Settings for Connection {
    const STORE: Store = STORE;

    fn values(&self) -> Vec<(String, PropValue)> {
        let encryption = ENCRYPTION.iter().find(|(_, e)| *e == self.encryption).map_or("", |(key, _)| key);
        let isolation = GRID_ISOLATION.iter().find(|(_, g)| *g == self.grid_isolation).map_or("", |(key, _)| key);
        vec![
            ("server".into(), PropValue::Text(self.server.clone())),
            ("user".into(), PropValue::Text(self.user.clone())),
            ("database".into(), PropValue::Text(self.database.clone())),
            ("encryption".into(), PropValue::Text(encryption.into())),
            ("trust_server_certificate".into(), PropValue::Bool(self.trust_server_certificate)),
            ("ssh".into(), PropValue::Text(self.ssh.clone().unwrap_or_default())),
            ("read_only".into(), PropValue::Bool(self.read_only)),
            ("grid_isolation".into(), PropValue::Text(isolation.into())),
        ]
    }

    fn edit(&self, set: &[(String, PropChange)]) -> Result<Self> {
        let mut new = self.clone();
        for (key, change) in set {
            match key.as_str() {
                "server" => new.server = settings::text(key, change)?,
                "user" => new.user = settings::text(key, change)?,
                "encryption" => new.encryption = settings::choice(key, change, &ENCRYPTION)?,
                "grid_isolation" => new.grid_isolation = settings::choice(key, change, &GRID_ISOLATION)?,
                "database" => new.database = settings::text(key, change)?,
                "trust_server_certificate" => new.trust_server_certificate = settings::flag(key, change)?,
                "read_only" => new.read_only = settings::flag(key, change)?,
                "ssh" => {
                    let hop = settings::text(key, change)?;
                    new.ssh = if hop.is_empty() { None } else { Some(tunnel::Hop::parse(&hop)?.name()) };
                }
                other => return Err(settings::unknown(other)),
            }
        }
        // Another server has another certificate.
        let same = new.server.eq_ignore_ascii_case(&self.server) && new.ssh == self.ssh;
        if !same && !set.iter().any(|(key, _)| key == "trust_server_certificate") {
            new.trust_server_certificate = false;
        }
        new.validate()?;
        Ok(new)
    }

    fn secret(&self) -> Secret {
        Connection::secret(self)
    }

    fn reconnects(&self, after: &Self) -> bool {
        // (These are only looked at by the plugin.)
        *after != Connection { database: after.database.clone(), read_only: after.read_only, grid_isolation: after.grid_isolation, ..self.clone() }
    }

    fn prepare(&self) -> Result<()> {
        match &self.ssh {
            Some(ssh) => tunnel::adopt(&tunnel::Hop::parse(ssh)?),
            None => Ok(()),
        }
    }
}

/// The saved connections, checked.
pub fn load() -> Result<BTreeMap<String, Connection>> {
    let connections: BTreeMap<String, Connection> = STORE.load()?;
    for connection in connections.values() {
        connection.validate()?;
    }
    Ok(connections)
}

/// One saved connection; its name may differ in letter case.
pub fn find(name: &str) -> Result<(String, Connection)> {
    let mut all = load()?;
    if let Some(c) = all.remove(name) {
        return Ok((name.to_owned(), c));
    }
    all.into_iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .ok_or_else(|| Failure::new(code::NOT_FOUND, format!("There is no saved connection named “{name}”")))
}

/// New connection… from the drive menu: asks until what is entered is
/// valid (or the form is cancelled), saves it, and returns its name.
pub async fn ask_new(job: &mut Job) -> Result<String> {
    let note = "Leave User empty to sign in with Windows as yourself; enter DOMAIN\\name for another Windows account, \
or a SQL Server login. A password is asked for when connecting and kept only in the OS credential store.";
    let mut values: BTreeMap<String, String> =
        ["name", "server", "user", "database"].into_iter().map(|k| (k.to_owned(), String::new())).collect();
    let mut message = note.to_owned();
    let mut tunnel_open = false;
    loop {
        let mut fields = vec![
            field("name", "Name", &values["name"]),
            field("server", "Server", &values["server"]),
            FormField { required: false, ..field("user", "User", &values["user"]) },
            FormField { required: false, ..field("database", "Database", &values["database"]) },
        ];
        fields.extend(tunnel::fields(&values)?);
        let sections = vec![tunnel::section(tunnel_open)];
        let answer = job.form_with("New SQL Server connection", message.clone(), sections, fields, vec![Choice::new("save", "Save")]).await?;
        if answer.choice != "save" {
            return Err(Failure::cancelled());
        }
        values.extend(answer.values.iter().map(|(k, v)| (k.clone(), v.trim().to_owned())));
        tunnel_open = false;
        let name = values["name"].clone();
        let through = match tunnel::entered(&values) {
            Ok(through) => through,
            Err(error) => {
                message = format!("{}\n{note}", error.message);
                tunnel_open = true;
                continue;
            }
        };
        let connection = Connection {
            ssh: through.as_ref().map(|(hop, _)| hop.name()),
            ..Connection::new(&values["server"], &values["user"], &values["database"])
        };
        let problem = match (validate_name(&name), connection.validate()) {
            (Err(e), _) | (_, Err(e)) => Some(e.message),
            _ if load()?.contains_key(&name) => Some(format!("A connection named “{name}” exists already.")),
            _ => None,
        };
        match problem {
            Some(problem) => message = format!("{problem}\n{note}"),
            None => {
                if let Some((hop, key)) = &through {
                    if !tunnel::save(hop, key.as_deref(), job).await? {
                        tunnel_open = true;
                        continue;
                    }
                }
                STORE.insert(&name, &connection)?;
                return Ok(name);
            }
        }
    }
}

/// Asks for the password of `connection` (`problem`: why again). Returns
/// it and whether to save it.
pub async fn ask_password(connection: &Connection, problem: Option<&str>, job: &mut Job) -> Result<(zeroize::Zeroizing<String>, bool)> {
    let who = match connection.sign_in() {
        SignIn::Windows(user) | SignIn::Sql(user) => user,
        SignIn::Integrated => String::new(),
    };
    let message = match problem {
        Some(problem) => format!("{problem}\n{who} on {}", connection.place()),
        None => format!("{who} on {}", connection.place()),
    };
    let mut answer = job
        .form(
            "Sign in to SQL Server",
            message,
            vec![FormField { key: "password".into(), label: "Password".into(), value: String::new(), secret: true, required: false, ..Default::default() }],
            vec![Choice::new("save", "Connect and save password"), Choice::new("connect", "Connect")],
        )
        .await?;
    if answer.choice != "save" && answer.choice != "connect" {
        return Err(Failure::cancelled());
    }
    let password = answer.values.remove("password").unwrap_or_default();
    Ok((zeroize::Zeroizing::new(password), answer.choice == "save"))
}

/// Asks whether to trust a server whose certificate isn't (`error` says
/// why); if so, remembers it for the connection.
pub async fn ask_trust(name: &str, connection: &Connection, error: &str, job: &mut Job) -> Result<Connection> {
    let answer = job
        .form(
            "Untrusted server certificate",
            format!(
                "{}\n{error}\n\nThe server's certificate wasn't issued by an authority this computer trusts (often a server's own, \
self-signed certificate). Connect anyway? The connection stays encrypted, but the server can't be verified. \
“{name}” will remember this.",
                connection.place()
            ),
            Vec::new(),
            vec![Choice::new("trust", "Trust this server")],
        )
        .await?;
    if answer.choice != "trust" {
        return Err(Failure::cancelled());
    }
    let trusted = Connection { trust_server_certificate: true, ..connection.clone() };
    STORE.replace(name, connection, &trusted, "The connection changed meanwhile; connect again")?;
    Ok(trusted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_says_how_to_sign_in() {
        assert_eq!(Connection::new("db", "", "").sign_in(), SignIn::Integrated);
        assert_eq!(Connection::new("db", r"CORP\ann", "").sign_in(), SignIn::Windows(r"CORP\ann".into()));
        assert_eq!(Connection::new("db", "sa", "").sign_in(), SignIn::Sql("sa".into()));
        assert_eq!(Connection::new("db", "sa", "").sign_in_label(), "sa");
        assert_eq!(Connection::new("db", "", "").sign_in_label(), "Windows (you)");
    }

    #[test]
    fn servers_as_ssms_takes_them() {
        let address = |s: &str| Connection::new(s, "", "").address();
        let a = |host: &str, instance: Option<&str>, port: Option<u16>| Address {
            host: host.into(),
            instance: instance.map(Into::into),
            port,
            transport: Transport::Any,
        };
        assert_eq!(address("db.example.com").unwrap(), a("db.example.com", None, None));
        assert_eq!(address(r"db\SQLEXPRESS").unwrap(), a("db", Some("SQLEXPRESS"), None));
        assert_eq!(address("db,14330").unwrap(), a("db", None, Some(14330)));
        assert_eq!(address(r"tcp:db\inst,1500").unwrap(), Address { transport: Transport::Tcp, ..a("db", Some("inst"), Some(1500)) });
        assert_eq!(address(r".\SQLEXPRESS").unwrap(), a("localhost", Some("SQLEXPRESS"), None));
        assert_eq!(address("(local)").unwrap(), a("localhost", None, None));
        for bad in ["", "db,", "db,0", "db,70000", r"db\", "two words", "np:", "np:db,1433", r"np:\\db\share", "np:two words"] {
            assert!(address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn local_servers_are_tried_by_their_named_pipe_first_on_windows() {
        let routes = |s: &str, windows: bool| Connection::new(s, "", "").address().unwrap().routes(windows, "MYPC");
        let pipe = |p: &str| Route::Pipe(p.to_owned());
        assert_eq!(routes(r".\SQLEXPRESS", true), [pipe(r"\\.\pipe\MSSQL$SQLEXPRESS\sql\query"), Route::Tcp]);
        assert_eq!(routes("(local)", true), [pipe(r"\\.\pipe\sql\query"), Route::Tcp]);
        assert_eq!(routes(r"mypc\Dev", true), [pipe(r"\\.\pipe\MSSQL$Dev\sql\query"), Route::Tcp], "this computer by its name");
        // A port, another server, tcp:, or not Windows: TCP.
        assert_eq!(routes("localhost,1433", true), [Route::Tcp]);
        assert_eq!(routes(r"db\SQLEXPRESS", true), [Route::Tcp]);
        assert_eq!(routes(r"tcp:.\SQLEXPRESS", true), [Route::Tcp]);
        assert_eq!(routes(r".\SQLEXPRESS", false), [Route::Tcp]);
        // np: its pipe only (on any computer, where Windows shares it).
        assert_eq!(routes(r"np:.\SQLEXPRESS", true), [pipe(r"\\.\pipe\MSSQL$SQLEXPRESS\sql\query")]);
        assert_eq!(routes(r"np:db", true), [pipe(r"\\db\pipe\sql\query")]);
        assert_eq!(routes(r"np:\\db\pipe\custom\query", true), [pipe(r"\\db\pipe\custom\query")]);
        let address = Connection::new(r"NP:\\.\pipe\sql\query", "", "").address().unwrap();
        assert_eq!(address.host, "localhost");
    }

    #[test]
    fn saved_as_little_as_needed_and_read_only_unless_said() {
        let c = Connection::new("db", "sa", "");
        let text = toml::to_string(&c).unwrap();
        assert_eq!(text, "server = \"db\"\nuser = \"sa\"\nread_only = true\n");
        // Written by hand without it: read-only too.
        let read: Connection = toml::from_str("server = \"db\"").unwrap();
        assert!(read.read_only);
        let full: Connection = toml::from_str(
            "server = \"db\"\nencryption = \"strict\"\ntrust_server_certificate = true\nread_only = false\ndatabase = \"Sales\"",
        )
        .unwrap();
        assert_eq!(full.encryption, Encryption::Strict);
        assert!(full.trust_server_certificate && !full.read_only);
        assert!(toml::from_str::<Connection>("server = \"db\"\npassword = \"no\"").is_err(), "passwords are never read from the file");
        assert_eq!(Connection::new("DB.example.com", "sa", "").secret().account, "sa@db.example.com");
    }
}
