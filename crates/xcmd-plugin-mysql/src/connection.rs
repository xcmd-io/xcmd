//! Saved connections: `[plugin.mysql.connections.<name>]` in the settings file.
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

pub const STORE: Store = Store { id: "mysql", label: "MariaDB / MySQL" };

/// The usual port.
pub const PORT: u16 = 3306;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    /// `host`, `host:port`, `[IPv6]:port`, or a Unix socket's path
    /// (`/run/mysqld/mysqld.sock`).
    pub server: String,
    pub user: String,
    /// The database to open first (empty: the list of databases).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub database: String,
    #[serde(default, skip_serializing_if = "Tls::is_default")]
    pub tls: Tls,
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
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn yes() -> bool {
    true
}

/// Whether the connection is encrypted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tls {
    /// If the server can (as the `mysql` client does); its certificate is
    /// checked all the same.
    #[default]
    Preferred,
    /// Always: fail if the server can't.
    Required,
    /// Never (a Unix socket never is).
    Disabled,
}

impl Tls {
    fn is_default(&self) -> bool {
        *self == Tls::Preferred
    }
}

/// Where a server is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Address {
    Tcp { host: String, port: u16 },
    Socket(String),
}

impl Connection {
    pub fn new(server: &str, user: &str, database: &str) -> Self {
        Self {
            server: server.trim().to_owned(),
            user: user.trim().to_owned(),
            database: database.trim().to_owned(),
            tls: Tls::default(),
            trust_server_certificate: false,
            read_only: true,
            ssh: None,
        }
    }

    pub fn address(&self) -> Result<Address> {
        let invalid = || Failure::new(code::INVALID_VALUE, "Enter the server as host or host:port (db.example.com:3306), or a socket's path");
        let text = self.server.trim();
        if text.starts_with('/') {
            return Ok(Address::Socket(text.to_owned()));
        }
        let (host, port) = if let Some(rest) = text.strip_prefix('[') {
            // [IPv6]:port
            let (host, after) = rest.split_once(']').ok_or_else(invalid)?;
            match after {
                "" => (host, None),
                _ => (host, Some(after.strip_prefix(':').ok_or_else(invalid)?)),
            }
        } else if text.matches(':').count() == 1 {
            let (host, port) = text.split_once(':').unwrap_or_default();
            (host, Some(port))
        } else {
            // A host, or an IPv6 address without a port.
            (text, None)
        };
        let port = match port {
            Some(p) => p.trim().parse::<u16>().ok().filter(|&p| p > 0).ok_or_else(invalid)?,
            None => PORT,
        };
        let host = host.trim();
        if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(invalid());
        }
        Ok(Address::Tcp { host: host.to_owned(), port })
    }

    pub fn validate(&self) -> Result<()> {
        let address = self.address()?;
        if let Some(ssh) = &self.ssh {
            tunnel::Hop::parse(ssh)?;
            if matches!(address, Address::Socket(_)) {
                return Err(Failure::new(code::INVALID_VALUE, "Through an SSH tunnel, enter the server as host or host:port (localhost is the SSH server itself), not a socket"));
            }
        }
        if self.user.is_empty() {
            return Err(Failure::new(code::INVALID_VALUE, "Enter the user to sign in as"));
        }
        if self.user.chars().any(char::is_control) || self.database.chars().any(char::is_control) {
            return Err(Failure::new(code::INVALID_VALUE, "The user and the database can't contain control characters"));
        }
        Ok(())
    }

    /// Its saved password's place in the credential store: one per account
    /// on a server, shared by connections to it.
    pub fn secret(&self) -> Secret {
        Secret::new("xcmd.mysql", ssh::via(format!("{}@{}", self.user, self.server.trim().to_lowercase()), self.ssh.as_deref()))
    }

    /// The server, and how it is reached if not straight.
    pub fn place(&self) -> String {
        ssh::via(self.server.clone(), self.ssh.as_deref())
    }
}

/// How `tls` is shown and set.
const TLS: [(&str, Tls); 3] = [("preferred", Tls::Preferred), ("required", Tls::Required), ("disabled", Tls::Disabled)];

/// The settings Properties shows, of the saved connections only.
pub fn declared() -> Vec<PropDecl> {
    vec![
        PropDecl::new("server", "Server", PropType::Text, CONNECTION).edit().only(Kind::Dir).hint("host, host:port, or the path of a Unix socket"),
        PropDecl::new("user", "User", PropType::Text, CONNECTION).edit().only(Kind::Dir),
        PropDecl::new("database", "Database", PropType::Text, CONNECTION).edit().only(Kind::Dir).hint("opened first; empty: the list of databases"),
        PropDecl::new("tls", "Encryption", PropType::Choice, CONNECTION).edit().only(Kind::Dir).choices(&[
            ("preferred", "If the server can (TLS)"),
            ("required", "Always (TLS)"),
            ("disabled", "Never"),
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
    ]
}

impl Settings for Connection {
    const STORE: Store = STORE;

    fn values(&self) -> Vec<(String, PropValue)> {
        let tls = TLS.iter().find(|(_, tls)| *tls == self.tls).map_or("", |(key, _)| key);
        vec![
            ("server".into(), PropValue::Text(self.server.clone())),
            ("user".into(), PropValue::Text(self.user.clone())),
            ("database".into(), PropValue::Text(self.database.clone())),
            ("tls".into(), PropValue::Text(tls.into())),
            ("trust_server_certificate".into(), PropValue::Bool(self.trust_server_certificate)),
            ("ssh".into(), PropValue::Text(self.ssh.clone().unwrap_or_default())),
            ("read_only".into(), PropValue::Bool(self.read_only)),
        ]
    }

    fn edit(&self, set: &[(String, PropChange)]) -> Result<Self> {
        let mut new = self.clone();
        for (key, change) in set {
            match key.as_str() {
                "server" => new.server = settings::text(key, change)?,
                "user" => new.user = settings::text(key, change)?,
                "tls" => new.tls = settings::choice(key, change, &TLS)?,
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
        *after != Connection { database: after.database.clone(), read_only: after.read_only, ..self.clone() }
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
    let note = "Server: host or host:port (3306 if not given), or the path of a Unix socket. \
A password is asked for when connecting and kept only in the OS credential store.";
    let mut values: BTreeMap<String, String> = ["name", "server", "user", "database"].into_iter().map(|k| (k.to_owned(), String::new())).collect();
    values.insert("server".into(), "localhost".into());
    let mut message = note.to_owned();
    let mut tunnel_open = false;
    loop {
        let mut fields = vec![
            field("name", "Name", &values["name"]),
            field("server", "Server", &values["server"]),
            field("user", "User", &values["user"]),
            FormField { required: false, ..field("database", "Database", &values["database"]) },
        ];
        fields.extend(tunnel::fields(&values)?);
        let sections = vec![tunnel::section(tunnel_open)];
        let answer = job.form_with("New MariaDB / MySQL connection", message.clone(), sections, fields, vec![Choice::new("save", "Save")]).await?;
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
    let who = format!("{} on {}", connection.user, connection.place());
    let message = match problem {
        Some(problem) => format!("{problem}\n{who}"),
        None => who,
    };
    let mut answer = job
        .form(
            "Sign in to MariaDB / MySQL",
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
                "{}\n{error}\n\nThe server's certificate wasn't issued by an authority this computer trusts (MySQL and MariaDB \
make their own, self-signed ones). Connect anyway? The connection stays encrypted, but the server can't be verified. \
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
    fn servers_are_hosts_ports_or_sockets() {
        let address = |s: &str| Connection::new(s, "root", "").address();
        let tcp = |host: &str, port: u16| Address::Tcp { host: host.into(), port };
        assert_eq!(address("db.example.com").unwrap(), tcp("db.example.com", 3306));
        assert_eq!(address("db:3307").unwrap(), tcp("db", 3307));
        assert_eq!(address("[::1]:3310").unwrap(), tcp("::1", 3310));
        assert_eq!(address("[::1]").unwrap(), tcp("::1", 3306));
        assert_eq!(address("fe80::1").unwrap(), tcp("fe80::1", 3306));
        assert_eq!(address("/run/mysqld/mysqld.sock").unwrap(), Address::Socket("/run/mysqld/mysqld.sock".into()));
        for bad in ["", "db:", "db:0", "db:70000", "two words", "[::1", "[::1]x"] {
            assert!(address(bad).is_err(), "{bad}");
        }
        assert!(Connection::new("db", "", "").validate().is_err(), "a user is needed");
    }

    #[test]
    fn saved_as_little_as_needed_and_read_only_unless_said() {
        let c = Connection::new("db", "root", "");
        assert_eq!(toml::to_string(&c).unwrap(), "server = \"db\"\nuser = \"root\"\nread_only = true\n");
        let read: Connection = toml::from_str("server = \"db\"\nuser = \"root\"").unwrap();
        assert!(read.read_only);
        assert_eq!(read.tls, Tls::Preferred);
        let full: Connection =
            toml::from_str("server = \"db\"\nuser = \"u\"\ntls = \"required\"\ntrust_server_certificate = true\ndatabase = \"shop\"").unwrap();
        assert_eq!(full.tls, Tls::Required);
        assert!(toml::from_str::<Connection>("server = \"db\"\nuser = \"u\"\npassword = \"no\"").is_err(), "passwords are never read from the file");
        assert_eq!(Connection::new("DB.example.com", "root", "").secret().account, "root@db.example.com");
    }
}
