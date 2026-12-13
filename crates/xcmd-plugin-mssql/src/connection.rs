//! Saved connections: `[plugin.mssql.connections.<name>]` in `xcmd.toml`.
//! Passwords are kept in the OS credential store, never in the file.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use xcmd_plugin_kit::connections::{validate_name, Store};
use xcmd_plugin_kit::credentials::Secret;
use xcmd_plugin_kit::{field, Failure, Job, Result};
use xcmd_protocol::{code, Choice, FormField};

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
        // `tcp:` as connection strings write it.
        let text = text.strip_prefix("tcp:").unwrap_or(text);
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
        Ok(Address { host: host.to_owned(), instance: instance.map(str::to_owned), port })
    }

    pub fn validate(&self) -> Result<()> {
        self.address()?;
        if self.user.chars().any(char::is_control) || self.database.chars().any(char::is_control) {
            return Err(Failure::new(code::INVALID_VALUE, "The user and the database can't contain control characters"));
        }
        Ok(())
    }

    /// Its saved password's place in the credential store: one per
    /// account on a server, shared by connections to it.
    pub fn secret(&self) -> Secret {
        Secret::new("xcmd.mssql", format!("{}@{}", self.user, self.server.trim().to_lowercase()))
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
    loop {
        let fields = vec![
            field("name", "Name", &values["name"]),
            field("server", "Server", &values["server"]),
            FormField { required: false, ..field("user", "User", &values["user"]) },
            FormField { required: false, ..field("database", "Database", &values["database"]) },
        ];
        let answer = job.form("New SQL Server connection", message.clone(), fields, vec![Choice::new("save", "Save")]).await?;
        if answer.choice != "save" {
            return Err(Failure::cancelled());
        }
        values = values.keys().map(|k| (k.clone(), answer.values.get(k).map_or("", |v| v.trim()).to_owned())).collect();
        let name = values["name"].clone();
        let connection = Connection::new(&values["server"], &values["user"], &values["database"]);
        let problem = match (validate_name(&name), connection.validate()) {
            (Err(e), _) | (_, Err(e)) => Some(e.message),
            _ if load()?.contains_key(&name) => Some(format!("A connection named “{name}” exists already.")),
            _ => None,
        };
        match problem {
            Some(problem) => message = format!("{problem}\n{note}"),
            None => {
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
        Some(problem) => format!("{problem}\n{who} on {}", connection.server),
        None => format!("{who} on {}", connection.server),
    };
    let mut answer = job
        .form(
            "Sign in to SQL Server",
            message,
            vec![FormField { key: "password".into(), label: "Password".into(), value: String::new(), secret: true, required: false }],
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
                connection.server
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
        let a = |host: &str, instance: Option<&str>, port: Option<u16>| Address { host: host.into(), instance: instance.map(Into::into), port };
        assert_eq!(address("db.example.com").unwrap(), a("db.example.com", None, None));
        assert_eq!(address(r"db\SQLEXPRESS").unwrap(), a("db", Some("SQLEXPRESS"), None));
        assert_eq!(address("db,14330").unwrap(), a("db", None, Some(14330)));
        assert_eq!(address(r"tcp:db\inst,1500").unwrap(), a("db", Some("inst"), Some(1500)));
        assert_eq!(address(r".\SQLEXPRESS").unwrap(), a("localhost", Some("SQLEXPRESS"), None));
        assert_eq!(address("(local)").unwrap(), a("localhost", None, None));
        for bad in ["", "db,", "db,0", "db,70000", r"db\", "two words"] {
            assert!(address(bad).is_err(), "{bad}");
        }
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
